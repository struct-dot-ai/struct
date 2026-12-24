//! The HTTP server: routing, the per-route key check, and the limits that protect the process.
//!
//! Routing follows the installation's ordered contract:
//!
//! - Routes are tried in the contract's order. The first whose path and method match answers.
//! - When paths match but no method does, the first such route answers 405 with an `Allow` header
//!   naming its method (HEAD and OPTIONS included: no route takes them).
//! - When no path matches, a path that matches once a trailing slash is added or removed is
//!   redirected there with 307, keeping the query.
//! - Anything else is 404 `{"detail": "Not Found"}`.
//! - A route whose last parameter takes the rest of the path (`rest_of_path` in the contract)
//!   matches every segment left, slashes included.
//! - A route the contract lists as `elsewhere` is found like any other, so it shadows the routes
//!   after it, and answers `404 not_available` before its body is read or anyone signs in.
//!
//! Each first-release or later route of the contract runs its checks in the hosted API's order: a
//! body that is not JSON (422) before the key (401, 403), and the key before the parameters and
//! body fields (422). An `elsewhere` route runs none of them: it returns 404 `not_available`
//! before reading its body or signing in.
//!
//! The router is built from a sign-in ([`crate::sign_in`]), which gives each request to a served
//! route the state that serves it, and from the [`Limits`] that protect the process: one set for
//! the whole router, however many states its sign-in serves.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use axum::Router;
use bytes::Bytes;
use futures_util::FutureExt;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::app::App;
use crate::auth::{self, Caller, KeyKind};
use crate::contract::{Contract, Credential, Endpoint, Status};
use crate::error::ApiError;
use crate::routes::{self, Built};
use crate::sign_in::SignIn;
use crate::store::telemetry::rollup_log;
use crate::validation;

/// Limits that protect the process. None of them is a rate limit: each bounds what one request,
/// or the requests in flight together, can take. They belong to the router, so every state its
/// sign-in serves shares them.
#[derive(Debug, Clone)]
pub struct Limits {
    /// The largest request body read, in bytes. A larger one is refused with 413 before more of it
    /// is read.
    pub max_body_bytes: usize,
    /// How long one request may run before it is stopped (503 `Request timed out`).
    pub request_timeout: Duration,
    /// How many requests may run at once. One more is refused with 503 `server_busy` without
    /// running.
    pub max_in_flight: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body_bytes: 4 * 1024 * 1024,
            request_timeout: Duration::from_secs(60),
            max_in_flight: 512,
        }
    }
}

/// What a handler is given: the request, its key and its parsed body.
pub struct Ctx {
    /// The state the request's sign-in picked.
    pub app: App,
    pub method: Method,
    /// The route's path template, such as `/api/ingest-keys/{key_id}`.
    pub template: &'static str,
    /// Path parameters, decoded, by name.
    pub params: Vec<(String, String)>,
    pub query: Option<String>,
    pub headers: HeaderMap,
    /// The JSON body, for a route that takes one; `None` when the body was empty.
    pub body: Option<Value>,
    /// The body as it was sent (empty for a route that takes none), for a route that reads it in
    /// its own order: `body`'s objects keep their keys sorted.
    pub raw_body: Bytes,
    /// Who signed in; `None` only on a route that takes no key.
    pub caller: Option<Caller>,
    /// How long the router lets the request run ([`Limits::request_timeout`]).
    pub request_timeout: Duration,
    /// Where the request came from, as audit lines record it: `api`, or the [`Via`] a server in
    /// front of the router marked it with, such as `mcp`.
    pub channel: &'static str,
}

impl Ctx {
    pub fn param(&self, name: &str) -> &str {
        self.params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or("")
    }

    /// Who signed in. Handlers of routes that take a key always have one.
    pub fn caller(&self) -> Result<&Caller, ApiError> {
        self.caller.as_ref().ok_or_else(ApiError::unauthorized)
    }
}

pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<Response, ApiError>> + Send>>;
pub type Handler = fn(Ctx) -> HandlerFuture;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Static(String),
    Param(String),
}

#[derive(Clone, Copy)]
enum Target {
    /// A route of the contract, built or not.
    Contract {
        endpoint: &'static Endpoint,
        built: Option<&'static Built>,
    },
    /// A route of the server's own (health, the OpenAPI document): no key, no body.
    Own(Handler),
}

struct Route {
    method: Method,
    template: &'static str,
    segments: Vec<Segment>,
    target: Target,
    /// The last parameter takes the rest of the path, slashes included.
    tail: bool,
}

fn segments(template: &str) -> Vec<Segment> {
    template
        .split('/')
        .map(
            |part| match part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
                Some(name) => Segment::Param(name.to_owned()),
                None => Segment::Static(part.to_owned()),
            },
        )
        .collect()
}

/// A route the router answers, as a sign-in or a server in front of the router sees it.
#[derive(Debug, Clone, Copy)]
pub struct RouteRef {
    /// The path template with the base path, such as `/api/monitors/{monitor_id}`.
    pub template: &'static str,
    /// The contract's route; `None` for the server's own (the banner, `/healthz`, `/readyz` and
    /// the OpenAPI document), which take no key.
    pub endpoint: Option<&'static Endpoint>,
}

impl RouteRef {
    /// What a caller must hold to call the route; [`Credential::None`] for one that takes no key.
    pub fn credential(&self) -> Credential {
        self.endpoint
            .and_then(|endpoint| endpoint.credential)
            .unwrap_or(Credential::None)
    }
}

impl Route {
    fn reference(&self) -> RouteRef {
        RouteRef {
            template: self.template,
            endpoint: match self.target {
                Target::Contract { endpoint, .. } => Some(endpoint),
                Target::Own(_) => None,
            },
        }
    }

    fn matches(&self, parts: &[String]) -> Option<Vec<(String, String)>> {
        if self.tail {
            let fixed = self.segments.len().checked_sub(1)?;
            if parts.len() < self.segments.len() {
                return None;
            }
            let mut params = Route {
                method: self.method.clone(),
                template: self.template,
                segments: self.segments[..fixed].to_vec(),
                target: self.target,
                tail: false,
            }
            .matches(&parts[..fixed])?;
            if let Some(Segment::Param(name)) = self.segments.last() {
                params.push((name.clone(), parts[fixed..].join("/")));
            }
            return Some(params);
        }
        if parts.len() != self.segments.len() {
            return None;
        }
        let mut params = Vec::new();
        for (segment, part) in self.segments.iter().zip(parts) {
            match segment {
                Segment::Static(text) if text == part => {}
                Segment::Param(name) if !part.is_empty() => {
                    params.push((name.clone(), part.clone()))
                }
                _ => return None,
            }
        }
        Some(params)
    }
}

/// Every route this server answers, in order.
struct RouteTable(Vec<Route>);

fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

fn table() -> &'static RouteTable {
    static TABLE: OnceLock<RouteTable> = OnceLock::new();
    TABLE.get_or_init(|| RouteTable::of(Contract::get()))
}

impl RouteTable {
    /// The server's own routes, then the contract's in its order.
    fn of(contract: &'static Contract) -> RouteTable {
        let built = routes::built();
        let mut table: Vec<Route> = routes::own()
            .into_iter()
            .map(|(method, template, handler)| Route {
                method,
                segments: segments(template),
                template,
                target: Target::Own(handler),
                tail: false,
            })
            .collect();
        for endpoint in &contract.endpoints {
            let template = leak(endpoint.full_path());
            let built = built
                .iter()
                .find(|b| b.method == endpoint.method && b.path == endpoint.path);
            table.push(Route {
                method: endpoint.method.clone(),
                segments: segments(template),
                template,
                target: Target::Contract { endpoint, built },
                tail: endpoint.rest_of_path,
            });
        }
        RouteTable(table)
    }
}

/// Whether a built handler exists for a route of the contract.
pub fn is_built(method: &Method, path: &str) -> bool {
    routes::built()
        .iter()
        .any(|b| b.method == *method && b.path == path)
}

enum Matched<'a> {
    Route(&'a Route, Vec<(String, String)>),
    WrongMethod(&'a Route),
    None,
}

impl RouteTable {
    fn find(&self, method: &Method, path: &str) -> Matched<'_> {
        let parts: Vec<String> = path.split('/').map(str::to_owned).collect();
        let mut wrong_method = None;
        for route in &self.0 {
            if let Some(params) = route.matches(&parts) {
                if route.method == *method {
                    return Matched::Route(route, params);
                }
                wrong_method = wrong_method.or(Some(route));
            }
        }
        wrong_method.map_or(Matched::None, Matched::WrongMethod)
    }
}

/// The path as the hosted API routes it: percent-decoded.
fn decoded_path(raw: &str) -> String {
    let bytes: Vec<u8> = percent_decode(raw.as_bytes());
    String::from_utf8_lossy(&bytes).into_owned()
}

fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'%' && index + 2 < input.len() {
            let hex = std::str::from_utf8(&input[index + 1..index + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(byte) = hex {
                output.push(byte);
                index += 3;
                continue;
            }
        }
        output.push(input[index]);
        index += 1;
    }
    output
}

/// The route a request names, found without running anything (no key check, no store).
fn matched_route(table: &'static RouteTable, request: &Request) -> Option<&'static str> {
    let path = decoded_path(request.uri().path());
    match table.find(request.method(), &path) {
        Matched::Route(route, _) => Some(route.template),
        Matched::WrongMethod(route) => Some(route.template),
        Matched::None => None,
    }
}

/// The route the router runs for `method` and `path` (the path as a request's URI writes it,
/// percent-encoded), found with no key and no store. `None` when the router answers without
/// running a route: no route has the method (405), or none has the path (404, or 307 to the same
/// path with its trailing slash added or removed when that one has a route). A route the contract
/// lists as `elsewhere` is found too; the router answers it `404 not_available` without a sign-in.
pub fn route_for(method: &Method, path: &str) -> Option<RouteRef> {
    match table().find(method, &decoded_path(path)) {
        Matched::Route(route, _) => Some(route.reference()),
        Matched::WrongMethod(_) | Matched::None => None,
    }
}

/// What dispatch found out, for the request log.
#[derive(Default)]
struct Outcome {
    route: Option<&'static str>,
    caller: Option<Caller>,
}

/// What the router holds: the sign-in and the limits. No state: each request's comes from its
/// sign-in.
struct Shared {
    table: &'static RouteTable,
    sign_in: Box<dyn SignIn>,
    limits: Limits,
    in_flight: Arc<Semaphore>,
}

async fn dispatch(shared: &Shared, request: Request, outcome: &mut Outcome) -> Response {
    let (parts, body) = request.into_parts();
    let raw_path = parts.uri.path().to_owned();
    let path = decoded_path(&raw_path);
    let table = shared.table;
    let (route, params) = match table.find(&parts.method, &path) {
        Matched::Route(route, params) => (route, params),
        Matched::WrongMethod(route) => {
            outcome.route = Some(route.template);
            return ApiError::method_not_allowed(route.method.as_str()).into_response();
        }
        Matched::None => {
            return not_found_or_redirect(table, &parts.headers, &raw_path, parts.uri.query())
        }
    };
    outcome.route = Some(route.template);
    let (handler, body, raw_body) = match route.target {
        Target::Own(handler) => (Some(handler), None, Bytes::new()),
        Target::Contract { endpoint, .. } if endpoint.status == Status::Elsewhere => {
            return ApiError::not_available().into_response();
        }
        Target::Contract { endpoint, built } => {
            let (body, raw_body) = if endpoint.takes_body {
                match read_body(
                    shared.limits.max_body_bytes,
                    &parts.headers,
                    body,
                    routes::body_limit(&endpoint.path),
                )
                .await
                {
                    Ok(body) => body,
                    Err(error) => return routes::body_error(&endpoint.path, error),
                }
            } else {
                (None, Bytes::new())
            };
            (built.map(|built| built.handler), body, raw_body)
        }
    };
    let reference = route.reference();
    let credential = reference.credential();
    let signed = match shared.sign_in.sign_in(reference, &parts).await {
        Ok(signed) => signed,
        Err(error) => return error.into_response(),
    };
    if credential != Credential::None {
        let Some(caller) = &signed.caller else {
            return ApiError::unauthorized().into_response();
        };
        if let Err(error) = auth::authorize(credential, caller) {
            return error.into_response();
        }
    }
    outcome.caller = signed.caller.clone();
    let Some(handler) = handler else {
        return ApiError::not_built_yet(route.method.as_str(), route.template).into_response();
    };
    // The only state a handler is given: the one this request's sign-in returned.
    let ctx = Ctx {
        app: signed.app,
        method: parts.method,
        template: route.template,
        params,
        query: parts.uri.query().map(str::to_owned),
        headers: parts.headers,
        body,
        raw_body,
        caller: signed.caller,
        request_timeout: shared.limits.request_timeout,
        channel: parts.extensions.get::<Via>().map_or("api", |via| via.0),
    };
    handler(ctx)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

/// Read a body up to the router's limit (or the route's own, when smaller), and decode it as the
/// hosted API does; with the bytes as they were sent.
async fn read_body(
    limit: usize,
    headers: &HeaderMap,
    body: Body,
    route_limit: Option<usize>,
) -> Result<(Option<Value>, Bytes), ApiError> {
    let limit = route_limit.map_or(limit, |route| route.min(limit));
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit as u64) {
        return Err(ApiError::request_too_large());
    }
    let bytes = axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| ApiError::request_too_large())?;
    let content_type = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let decoded = validation::decode_body(content_type, &bytes)?;
    Ok((decoded, bytes))
}

/// 307 to the same path with the trailing slash added or removed, when that matches a route.
fn not_found_or_redirect(
    table: &RouteTable,
    headers: &HeaderMap,
    raw_path: &str,
    query: Option<&str>,
) -> Response {
    if raw_path != "/" {
        let other = match raw_path.strip_suffix('/') {
            Some(without) => without.to_owned(),
            None => format!("{raw_path}/"),
        };
        if !matches!(
            table.find(&Method::GET, &decoded_path(&other)),
            Matched::None
        ) {
            let scheme = match headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
            {
                Some(proto) if proto.split(',').next().map(str::trim) == Some("https") => "https",
                _ => "http",
            };
            let host = headers
                .get(http::header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("localhost");
            let location = match query {
                Some(query) => format!("{scheme}://{host}{other}?{query}"),
                None => format!("{scheme}://{host}{other}"),
            };
            if let Ok(location) = HeaderValue::from_str(&location) {
                let mut response = Response::new(Body::empty());
                *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
                response.headers_mut().insert(LOCATION, location);
                response
                    .headers_mut()
                    .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
                return response;
            }
        }
    }
    ApiError::not_found().into_response()
}

static X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Where a request came from when a server in front of the router sent it in process, such as the
/// MCP server's tool calls (`Via("mcp")`). It travels in the request's extensions, which a caller
/// over HTTP cannot set. The request log line shows it (`via`) and the audit lines of changes
/// (`channel`, `api` without it); no route's answer or stored record changes with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Via(pub &'static str);

/// The id a request is answered and logged with: the caller's `x-request-id` when it is 1 to 128
/// visible ASCII characters, else a new UUID. A server that answers a request outside the router
/// marks its answer with it as the router does.
pub fn request_id(headers: &HeaderMap) -> String {
    headers
        .get(&X_REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .filter(|id| !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_graphic()))
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

/// Every request: the in-flight limit, the time limit, a 500 for a handler that panics, the
/// headers every answer carries, and one log line.
async fn handle(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let started = Instant::now();
    let method = request.method().clone();
    let id = request_id(request.headers());
    let via = request.extensions().get::<Via>().map_or("-", |via| via.0);
    let https = request
        .headers()
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|proto| proto.split(',').next().map(str::trim) == Some("https"));
    let mut outcome = Outcome::default();
    let mut rollups = rollup_log::RollupLog::default();
    let mut response = match shared.in_flight.clone().try_acquire_owned() {
        Err(_) => {
            // Only the route is looked up, so the answer carries that route's headers.
            outcome.route = matched_route(shared.table, &request);
            ApiError::server_busy().into_response()
        }
        Ok(_permit) => {
            let limit = shared.limits.request_timeout;
            let run = AssertUnwindSafe(dispatch(&shared, request, &mut outcome)).catch_unwind();
            let (result, log) = rollup_log::collect(tokio::time::timeout(limit, run)).await;
            rollups = log;
            match result {
                Ok(Ok(response)) => response,
                Ok(Err(_panic)) => {
                    tracing::error!(request_id = %id, "a handler panicked");
                    ApiError::internal().into_response()
                }
                Err(_elapsed) => ApiError::timed_out().into_response(),
            }
        }
    };
    let headers = response.headers_mut();
    let policy = headers
        .get(http::header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !policy.contains("frame-ancestors") {
        headers.append(
            http::header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("frame-ancestors 'none'"),
        );
    }
    headers
        .entry(http::header::X_FRAME_OPTIONS)
        .or_insert(HeaderValue::from_static("DENY"));
    headers
        .entry(http::header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    headers
        .entry(http::header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("same-origin"));
    if https {
        headers
            .entry(http::header::STRICT_TRANSPORT_SECURITY)
            .or_insert(HeaderValue::from_static("max-age=86400"));
    }
    if let Ok(value) = HeaderValue::from_str(&id) {
        headers.insert(X_REQUEST_ID.clone(), value);
    }
    if let Some((name, value)) = outcome
        .route
        .and_then(|route| routes::route_header(&method, route))
    {
        headers.insert(name, value);
    }
    if method == Method::HEAD {
        // An answer to HEAD has headers only.
        *response.body_mut() = Body::empty();
    }
    let status = response.status().as_u16();
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    let route = outcome.route.unwrap_or("-");
    let key_kind = outcome
        .caller
        .as_ref()
        .map(|c| c.kind().map_or("vouched", KeyKind::token_type))
        .unwrap_or("-");
    let key_id = outcome
        .caller
        .as_ref()
        .map(|c| c.key_id().to_owned())
        .unwrap_or_default();
    macro_rules! request_line {
        ($level:expr) => {
            tracing::event!(
                target: "struct_api::request", $level,
                request_id = %id, %method, route, status, duration_ms, key_kind, key_id, via,
                rollup_catalog = rollups.catalog,
                rollup_catalog_result = rollups.catalog_result,
                rollup_catalog_age_ms = rollups.catalog_age_ms,
                rollup_hits = rollups.hits,
                rollup_misses = rollups.misses,
                rollup_raw_edges = rollups.raw_edges,
                rollup_miss_reason = rollups.miss_reason,
                "request"
            )
        };
    }
    if status >= 500 {
        request_line!(tracing::Level::WARN);
    } else {
        request_line!(tracing::Level::INFO);
    }
    response
}

/// The router: every route of the contract and the server's own, all of them within `limits`.
/// Each request to a route it serves runs on the state `sign_in` returns for it; an `elsewhere`
/// route is answered 404 `not_available` without a sign-in. One installation passes
/// [`crate::sign_in::InstallationKeys`].
pub fn router(sign_in: impl SignIn, limits: Limits) -> Router {
    router_on(table(), sign_in, limits)
}

fn router_on(table: &'static RouteTable, sign_in: impl SignIn, limits: Limits) -> Router {
    let in_flight = Arc::new(Semaphore::new(limits.max_in_flight.max(1)));
    Router::new().fallback(handle).with_state(Arc::new(Shared {
        table,
        sign_in: Box::new(sign_in),
        limits,
        in_flight,
    }))
}

/// Serve `router` on `listener` until `shutdown` resolves, then finish the requests in flight.
pub async fn serve(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
}

/// The routes of the contract this server answers, with whether each is built; for the OpenAPI
/// document and the tests.
pub fn contract_routes() -> Vec<(&'static Endpoint, Option<&'static Built>)> {
    table()
        .0
        .iter()
        .filter_map(|route| match route.target {
            Target::Contract { endpoint, built } => Some((endpoint, built)),
            Target::Own(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sign_in::SignedIn;
    use tower::ServiceExt;

    #[test]
    fn percent_decoding_keeps_what_is_not_an_escape() {
        assert_eq!(decoded_path("/api/x%20y/%41"), "/api/x y/A");
        assert_eq!(decoded_path("/api/100%"), "/api/100%");
        assert_eq!(decoded_path("/api/%zz"), "/api/%zz");
    }

    #[test]
    fn a_parameter_matches_one_non_empty_segment() {
        let route = Route {
            method: Method::GET,
            template: "/api/ingest-keys/{key_id}",
            segments: segments("/api/ingest-keys/{key_id}"),
            target: Target::Own(|_| Box::pin(async { Err(ApiError::internal()) })),
            tail: false,
        };
        let parts = |path: &str| path.split('/').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            route.matches(&parts("/api/ingest-keys/k1")),
            Some(vec![("key_id".into(), "k1".into())])
        );
        assert_eq!(route.matches(&parts("/api/ingest-keys/")), None);
        assert_eq!(route.matches(&parts("/api/ingest-keys/k1/x")), None);
    }

    #[test]
    fn an_unknown_path_is_not_a_registered_route() {
        let path = format!("{}//", Contract::get().base_path);
        assert!(route_for(&Method::GET, &path).is_none());
        assert!(matches!(table().find(&Method::GET, &path), Matched::None));
        let response = not_found_or_redirect(table(), &HeaderMap::new(), &path, None);
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!response.headers().contains_key(LOCATION));
    }

    /// The routes of [`crate::contract::sample`].
    fn sample_table() -> &'static RouteTable {
        let contract = crate::contract::sample(serde_json::json!({})).unwrap();
        Box::leak(Box::new(RouteTable::of(Box::leak(Box::new(contract)))))
    }

    /// A sign-in that fails every request it is asked about.
    struct Unavailable;

    #[async_trait::async_trait]
    impl SignIn for Unavailable {
        async fn sign_in(
            &self,
            _: RouteRef,
            _: &http::request::Parts,
        ) -> Result<SignedIn, ApiError> {
            Err(ApiError::credential_store_unavailable())
        }
    }

    #[tokio::test]
    async fn an_elsewhere_route_answers_not_available_before_anyone_signs_in() {
        let router = router_on(sample_table(), Unavailable, Limits::default());
        let get = |path: &str| Request::get(path).body(Body::empty()).unwrap();
        let reserved = router
            .clone()
            .oneshot(get("/api/things/reserved"))
            .await
            .unwrap();
        assert_eq!(reserved.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(reserved.into_body(), 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, ApiError::not_available().body());
        let other = router.oneshot(get("/api/things/t1")).await.unwrap();
        assert_eq!(other.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn an_elsewhere_route_never_polls_its_body() {
        let contract = crate::contract::sample(serde_json::json!({"method": "POST"})).unwrap();
        let table = Box::leak(Box::new(RouteTable::of(Box::leak(Box::new(contract)))));
        let limits = Limits {
            request_timeout: Duration::from_secs(1),
            ..Limits::default()
        };
        let router = router_on(table, Unavailable, limits);
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = polls.clone();
        // A JSON body that never finishes: reading it would wait for the time limit.
        let body = Body::from_stream(futures_util::stream::poll_fn(move |_| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::task::Poll::<Option<Result<Bytes, std::io::Error>>>::Pending
        }));
        let request = Request::post("/api/things/reserved")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, "100")
            .body(body)
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, ApiError::not_available().body());
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_rest_of_path_route_takes_every_segment_left() {
        let table = sample_table();
        let Matched::Route(route, params) = table.find(&Method::GET, "/api/files/a/b/c") else {
            panic!("no route takes the rest of the path");
        };
        assert_eq!(route.template, "/api/files/{path}");
        assert_eq!(params, [("path".to_owned(), "a/b/c".to_owned())]);
        assert!(matches!(
            table.find(&Method::GET, "/api/things/a/b"),
            Matched::None
        ));
        let observation = "/api/observations/scopes/s1/observations/a/b";
        assert_eq!(
            route_for(&Method::GET, observation).map(|route| route.template),
            Some("/api/observations/scopes/{scope_id}/observations/{observation_id}")
        );
    }
}
