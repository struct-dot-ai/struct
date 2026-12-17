//! The contract this server meets, read from `contract/` in this crate.
//!
//! `endpoints.json` lists this installation's first-release and later routes in routing order.
//! `openapi.json` describes their parameters, request bodies and responses.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use http::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::auth::Scope;

/// The route contract, as kept in `contract/endpoints.json`.
pub const ENDPOINTS_JSON: &str = include_str!("../contract/endpoints.json");
/// The shapes contract, as written in `contract/openapi.json`.
pub const SHAPES_JSON: &str = include_str!("../contract/openapi.json");

/// Whether and when this server serves a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    FirstRelease,
    Later,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::FirstRelease => "first_release",
            Status::Later => "later",
        }
    }
}

/// The key a route needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Credential {
    /// The administrator key.
    Admin,
    /// The administrator key, or an API key with this scope.
    Scope(Scope),
    /// The administrator key or any API key.
    AnyKey,
    /// A signed ingest key, or an API key with `observations:read`.
    ConfigReader,
    /// A signed-in person; no key.
    Person,
    /// A signed-in person, or the administrator key.
    PersonOrAdmin,
    /// No key.
    None,
}

impl Credential {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "admin" => Credential::Admin,
            "any_key" => Credential::AnyKey,
            "config_reader" => Credential::ConfigReader,
            "person" => Credential::Person,
            "person_or_admin" => Credential::PersonOrAdmin,
            "none" => Credential::None,
            _ => Credential::Scope(Scope::parse(text.strip_prefix("key:")?)?),
        })
    }

    pub fn as_string(self) -> String {
        match self {
            Credential::Admin => "admin".into(),
            Credential::Scope(scope) => format!("key:{}", scope.as_str()),
            Credential::AnyKey => "any_key".into(),
            Credential::ConfigReader => "config_reader".into(),
            Credential::Person => "person".into(),
            Credential::PersonOrAdmin => "person_or_admin".into(),
            Credential::None => "none".into(),
        }
    }
}

/// One route of the contract.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub method: Method,
    /// The path without the base path.
    pub path: String,
    pub group: String,
    pub status: Status,
    pub credential: Option<Credential>,
    pub reason: Option<String>,
    /// Whether the route takes a JSON body.
    pub takes_body: bool,
}

impl Endpoint {
    /// The path a client requests: the base path, then the route's path.
    pub fn full_path(&self) -> String {
        format!("{}{}", Contract::get().base_path, self.path)
    }
}

/// An error answer the contract documents.
#[derive(Debug, Clone, Deserialize)]
pub struct DocumentedError {
    pub status: u16,
    pub body: Value,
    pub when: String,
}

/// The whole contract.
#[derive(Debug)]
pub struct Contract {
    pub base_path: String,
    pub api_key_scopes: Vec<String>,
    pub errors: Vec<DocumentedError>,
    pub endpoints: Vec<Endpoint>,
    /// `contract/openapi.json`.
    pub shapes: Value,
}

#[derive(Deserialize)]
struct RawContract {
    format: String,
    base_path: String,
    api_key_scopes: Vec<String>,
    errors: Vec<DocumentedError>,
    endpoints: Vec<RawEndpoint>,
}

#[derive(Deserialize)]
struct RawEndpoint {
    method: String,
    path: String,
    group: String,
    status: String,
    credential: String,
    reason: Option<String>,
}

impl Contract {
    /// The contract embedded in this build. It is checked by this crate's tests, so reading it
    /// cannot fail in a build that passed them.
    pub fn get() -> &'static Contract {
        static CONTRACT: OnceLock<Contract> = OnceLock::new();
        CONTRACT.get_or_init(|| {
            Contract::parse(ENDPOINTS_JSON, SHAPES_JSON).expect("the embedded contract is valid")
        })
    }

    pub fn parse(endpoints: &str, shapes: &str) -> Result<Contract, String> {
        let raw: RawContract =
            serde_json::from_str(endpoints).map_err(|e| format!("endpoints.json: {e}"))?;
        if raw.format != "struct-api-contract/1" {
            return Err(format!("endpoints.json: unknown format {}", raw.format));
        }
        let shapes: Value =
            serde_json::from_str(shapes).map_err(|e| format!("openapi.json: {e}"))?;
        let mut endpoints = Vec::with_capacity(raw.endpoints.len());
        for entry in raw.endpoints {
            let name = format!("{} {}", entry.method, entry.path);
            let method = Method::from_bytes(entry.method.as_bytes())
                .map_err(|_| format!("{name}: bad method"))?;
            let status = match entry.status.as_str() {
                "first_release" => Status::FirstRelease,
                "later" => Status::Later,
                other => return Err(format!("{name}: unknown status {other}")),
            };
            let credential = Credential::parse(&entry.credential)
                .ok_or_else(|| format!("{name}: unrecognized credential"))?;
            if status != Status::FirstRelease && entry.reason.as_deref().unwrap_or("").is_empty() {
                return Err(format!(
                    "{name}: a route that is not in the first release needs a reason"
                ));
            }
            let operation = shapes.pointer(&format!(
                "/paths/{}/{}",
                entry.path.replace('~', "~0").replace('/', "~1"),
                entry.method.to_ascii_lowercase()
            ));
            if operation.is_none() {
                return Err(format!(
                    "{name}: openapi.json must hold exactly the routes this server serves"
                ));
            }
            let takes_body = operation.is_some_and(|op| op.get("requestBody").is_some());
            endpoints.push(Endpoint {
                method,
                path: entry.path,
                group: entry.group,
                status,
                credential: Some(credential),
                reason: entry.reason,
                takes_body,
            });
        }
        Ok(Contract {
            base_path: raw.base_path,
            api_key_scopes: raw.api_key_scopes,
            errors: raw.errors,
            endpoints,
            shapes,
        })
    }

    /// The served routes (`first_release` and `later`), in contract order.
    pub fn served(&self) -> impl Iterator<Item = &Endpoint> {
        self.endpoints.iter()
    }

    /// Endpoints by full path, in contract order.
    pub fn by_path(&self) -> BTreeMap<String, Vec<&Endpoint>> {
        let mut paths: BTreeMap<String, Vec<&Endpoint>> = BTreeMap::new();
        for endpoint in &self.endpoints {
            paths
                .entry(endpoint.full_path())
                .or_default()
                .push(endpoint);
        }
        paths
    }

    /// The operation object of a served route in `openapi.json`.
    pub fn operation(&self, method: &Method, path: &str) -> Option<&Value> {
        self.shapes.pointer(&format!(
            "/paths/{}/{}",
            path.replace('~', "~0").replace('/', "~1"),
            method.as_str().to_ascii_lowercase()
        ))
    }

    /// A shape of `openapi.json` by name.
    pub fn shape(&self, name: &str) -> Option<&Value> {
        self.shapes.pointer(&format!("/components/schemas/{name}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn the_embedded_contract_is_valid_and_lists_each_route_once() {
        let contract = Contract::get();
        let mut seen = HashSet::new();
        for endpoint in &contract.endpoints {
            assert!(
                seen.insert((endpoint.method.clone(), endpoint.path.clone())),
                "{} {}",
                endpoint.method,
                endpoint.path
            );
        }
        assert!(contract.served().count() > 0);
        assert_eq!(contract.base_path, "/api");
    }

    #[test]
    fn the_contract_scopes_are_the_scopes_this_server_knows() {
        let contract = Contract::get();
        let known: Vec<&str> = Scope::ALL.iter().map(|scope| scope.as_str()).collect();
        assert_eq!(contract.api_key_scopes, known);
        let shape = contract
            .shape("ApiKeyScope")
            .expect("the API key scope shape");
        assert_eq!(shape["enum"], serde_json::json!(known));
    }
}
