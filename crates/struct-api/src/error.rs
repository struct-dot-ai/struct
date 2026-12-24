//! The error envelope every route answers with: `{"detail": ...}`.
//!
//! `detail` is one of three things, as clients of the hosted API read it:
//!
//! - text, such as `{"detail": "Unauthorized"}`;
//! - a typed refusal, `{"detail": {"code": "...", "message": "..."}}`, whose `code` clients branch on;
//! - a list of validation problems for a 422 (see [`crate::validation`]).
//!
//! A typed refusal means the server refused before changing anything. A 5xx whose detail is text
//! makes no such promise, so a timeout answers with text: a change may have been saved before the
//! request was stopped.

use axum::response::{IntoResponse, Response};
use http::header::{HeaderName, HeaderValue, ALLOW, CONTENT_TYPE, RETRY_AFTER};
use http::StatusCode;
use serde::Serialize;
use serde_json::{json, Value};

use crate::validation::Issue;

/// What `detail` holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Detail {
    Text(String),
    Typed { code: String, message: String },
    Validation(Vec<Issue>),
}

/// An error answer: a status, a `detail` and any headers it needs.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub status: StatusCode,
    pub detail: Detail,
    pub headers: Vec<(HeaderName, HeaderValue)>,
}

/// The message of every `api_key_scope_required` refusal.
pub const API_KEY_SCOPE_REQUIRED: &str =
    "This API key does not have the scope this route needs. Create a key that has it.";
/// The message of every `observation_configuration_not_permitted` refusal.
pub const OBSERVATION_CONFIGURATION_NOT_PERMITTED: &str =
    "This key cannot read configured observations for this service and environment. Use a signed \
     ingest key (pk-v2.) that reads them, or an API key (sk-) with the observations:read scope and \
     a grant for the pair.";
/// The message of every `credential_store_unavailable` refusal.
pub const CREDENTIAL_STORE_UNAVAILABLE: &str =
    "Struct could not check this key right now. Retry later.";

impl ApiError {
    pub fn text(status: StatusCode, text: impl Into<String>) -> Self {
        Self {
            status,
            detail: Detail::Text(text.into()),
            headers: Vec::new(),
        }
    }

    pub fn typed(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            detail: Detail::Typed {
                code: code.into(),
                message: message.into(),
            },
            headers: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.push((name, value));
        self
    }

    /// 401: no key, an unknown or expired key, or a kind of key the route does not take.
    pub fn unauthorized() -> Self {
        Self::text(StatusCode::UNAUTHORIZED, "Unauthorized")
    }

    /// 403: an API key without the scope a `key:<scope>` route needs.
    pub fn api_key_scope_required() -> Self {
        Self::typed(
            StatusCode::FORBIDDEN,
            "api_key_scope_required",
            API_KEY_SCOPE_REQUIRED,
        )
    }

    /// 403: a key that may not read the Observation configuration it asked for.
    pub fn observation_configuration_not_permitted() -> Self {
        Self::typed(
            StatusCode::FORBIDDEN,
            "observation_configuration_not_permitted",
            OBSERVATION_CONFIGURATION_NOT_PERMITTED,
        )
    }

    /// 503: the key store could not be read, so no key could be checked.
    pub fn credential_store_unavailable() -> Self {
        Self::typed(
            StatusCode::SERVICE_UNAVAILABLE,
            "credential_store_unavailable",
            CREDENTIAL_STORE_UNAVAILABLE,
        )
    }

    /// 403: a signed-in member on a route only an admin may call.
    pub fn admin_required() -> Self {
        Self::typed(
            StatusCode::FORBIDDEN,
            "admin_required",
            "Only an admin can do this. Ask an admin of this Struct.",
        )
    }

    /// 403: a change signed in by a session cookie without that session's CSRF token.
    pub fn csrf_token_invalid() -> Self {
        Self::typed(
            StatusCode::FORBIDDEN,
            "csrf_token_invalid",
            "This change needs the session's CSRF token in the x-struct-csrf header. Read it from GET /api/auth/session.",
        )
    }

    /// 404 for a path no route has, as the hosted API answers it.
    pub fn not_found() -> Self {
        Self::text(StatusCode::NOT_FOUND, "Not Found")
    }

    /// 405 for a method the path does not take. `allow` is the method of the first route listed
    /// with this path, as the hosted API names it.
    pub fn method_not_allowed(allow: &str) -> Self {
        let error = Self::text(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
        match HeaderValue::from_str(allow) {
            Ok(value) => error.with_header(ALLOW, value),
            Err(_) => error,
        }
    }

    /// 422 with the validation problems found, in the order the hosted API reports them.
    /// No secret is repeated in it ([`crate::validation::mask_secrets`]).
    pub fn validation(mut issues: Vec<Issue>) -> Self {
        crate::validation::mask_secrets(&mut issues);
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: Detail::Validation(issues),
            headers: Vec::new(),
        }
    }

    /// The same error with the values of `fields` hidden as well, wherever a 422's problems would
    /// repeat them ([`crate::validation::mask_secrets_with`]): the secret fields of the server's
    /// receivers. Without fields, and for any other error, it is returned as it is.
    pub fn hiding(mut self, fields: &[String]) -> Self {
        if let (Detail::Validation(issues), false) = (&mut self.detail, fields.is_empty()) {
            crate::validation::mask_secrets_with(issues, fields);
        }
        self
    }

    /// 500. The body never says what failed.
    pub fn internal() -> Self {
        Self::text(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
    }

    /// 501 for a route of the contract this server has not built yet.
    pub fn not_built_yet(method: &str, path: &str) -> Self {
        Self::typed(
            StatusCode::NOT_IMPLEMENTED,
            "not_built_yet",
            format!("This route is not built yet: {method} {path}."),
        )
    }

    /// 404 for a route the contract lists as `elsewhere`: another service answers it.
    pub fn not_available() -> Self {
        Self::typed(
            StatusCode::NOT_FOUND,
            "not_available",
            "Another service answers this route. This server does not serve it.",
        )
    }

    /// 413 for a body over the configured limit; nothing past the limit was read.
    pub fn request_too_large() -> Self {
        Self::typed(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "The request body is larger than this server accepts.",
        )
    }

    /// 503 when the server is at its limit of requests in flight. Nothing ran.
    pub fn server_busy() -> Self {
        Self::typed(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_busy",
            "Struct is busy. Retry later.",
        )
        .with_header(RETRY_AFTER, HeaderValue::from_static("1"))
    }

    /// 503 when a request ran past the configured limit and was stopped. Text, not typed: a
    /// change may have been saved before it stopped.
    pub fn timed_out() -> Self {
        Self::text(StatusCode::SERVICE_UNAVAILABLE, "Request timed out")
    }

    /// The JSON body, `{"detail": ...}`.
    pub fn body(&self) -> Value {
        let detail = match &self.detail {
            Detail::Text(text) => Value::String(text.clone()),
            Detail::Typed { code, message } => json!({ "code": code, "message": message }),
            Detail::Validation(issues) => Value::Array(issues.iter().map(Issue::to_json).collect()),
        };
        json!({ "detail": detail })
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.status.as_u16(), self.body())
    }
}

impl std::error::Error for ApiError {}

/// `{"detail": ...}` written with the hosted API's field order.
#[derive(Serialize)]
struct Envelope<'a> {
    detail: &'a Detail,
}

impl Serialize for Detail {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Typed<'a> {
            code: &'a str,
            message: &'a str,
        }
        match self {
            Detail::Text(text) => serializer.serialize_str(text),
            Detail::Typed { code, message } => Typed { code, message }.serialize(serializer),
            Detail::Validation(issues) => issues.serialize(serializer),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = json_response(
            self.status,
            &Envelope {
                detail: &self.detail,
            },
        );
        let headers = response.headers_mut();
        for (name, value) in self.headers {
            headers.insert(name, value);
        }
        response
    }
}

/// A JSON answer written as the hosted API writes it: compact, UTF-8, `application/json`.
pub fn json_response<T: Serialize + ?Sized>(status: StatusCode, body: &T) -> Response {
    match serde_json::to_vec(body) {
        Ok(bytes) => {
            let mut response = Response::new(axum::body::Body::from(bytes));
            *response.status_mut() = status;
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        }
        Err(error) => {
            tracing::error!(%error, "could not write a JSON answer");
            let mut response = Response::new(axum::body::Body::from(
                r#"{"detail":"Internal Server Error"}"#,
            ));
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_detail_shape_is_written_as_clients_read_it() {
        assert_eq!(
            ApiError::unauthorized().body(),
            json!({"detail": "Unauthorized"})
        );
        assert_eq!(
            ApiError::api_key_scope_required().body(),
            json!({"detail": {"code": "api_key_scope_required", "message": API_KEY_SCOPE_REQUIRED}})
        );
        assert_eq!(
            ApiError::not_built_yet("GET", "/api/monitors/").body(),
            json!({"detail": {"code": "not_built_yet", "message": "This route is not built yet: GET /api/monitors/."}})
        );
        assert_eq!(
            ApiError::validation(Vec::new()).body(),
            json!({"detail": []})
        );
    }
}
