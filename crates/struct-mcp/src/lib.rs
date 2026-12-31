//! Struct's MCP server: the Model Context Protocol over Streamable HTTP, at `POST /mcp` on the
//! server's own port, in the server's process.
//!
//! **The protocol.** The [`rmcp`] SDK serves both of its eras on the one endpoint: revision
//! 2026-07-28, where every request carries its version and the server keeps no session, and the
//! `initialize` handshake of 2025-11-25 and earlier, served here without sessions too. It checks
//! the request headers against the body (`MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`) and the
//! protocol version. Answers are JSON (no stream): no tool sends progress.
//!
//! **Who may call.** Every request needs a key in `Authorization: Bearer`: the administrator key or
//! an API key. An ingest key is refused with 403: it belongs to SDKs. A request whose `Origin`
//! header names an origin the operator has not listed ([`McpConfig::allowed_origins`]) is refused
//! with 403 before its key is read; agents and command-line clients send none. The `Host` header is
//! not checked: a server behind proxies has no one name, and a page a browser loads cannot send the
//! key. There is one installation, so a tool always acts on it; the key decides only what it may
//! do.
//!
//! **Tools.** Each tool call is one call to an API route its tool names ([`tools`]), made in
//! process through the API's own router with the caller's own key: the route checks the key, the
//! body and what it may do exactly as for any other caller, answers and masks as it always does,
//! and its request log line says `via=mcp` ([`struct_api::Via`]), as do the audit lines of the
//! changes it makes (`channel=mcp`). `tools/list` shows only the tools whose routes the key may
//! call. A tool's answer is the route's JSON as structured content; a route's refusal is a tool
//! error that carries the route's status and answer.
//!
//! **Bumping the SDK.** `rmcp` is pinned exactly (`=3.13.0`), so no `cargo update` moves it. To
//! bump it: read its changelog since the pinned version for the transport, the protocol versions
//! and the header checks; change the pin and run `cargo update -p rmcp --precise <version>`; run
//! this crate's tests, which cover both eras and every refusal; regenerate
//! `image/licenses/rust-crates.tsv` with `image/rust-crates.sh` and read the new crates' licences;
//! then run a scripted client of both eras against the built image.

pub mod tools;

use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS, AUTHORIZATION, CONTENT_TYPE, HOST,
    ORIGIN, RETRY_AFTER, VARY, WWW_AUTHENTICATE,
};
use http::{HeaderValue, Method, StatusCode};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{json, Map, Value};
use struct_api::auth::{self, bearer, Caller, KeyKind};
use struct_api::{route_for, SignIn, Via};
use tokio::sync::Semaphore;
use tower::ServiceExt;

use tools::{Body as ToolBody, Hint, ToolDef};

/// The endpoint's path.
pub const PATH: &str = "/mcp";

/// What `via` the API's request log line shows for a tool's call.
pub const VIA: Via = Via("mcp");

/// The largest answer of a route a tool reads back.
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;

/// What the server tells a client about itself when it connects.
const INSTRUCTIONS: &str = "Struct watches one installation's telemetry with monitors and sends \
their alerts to notification groups of Slack channels, webhooks and PagerDuty services. Before \
writing a monitor's condition, read condition_guide and find names with describe_telemetry; check \
the condition with preview_monitor. Observations tell Struct's SDKs to capture more from running \
code without a deployment: check SIL with validate_observations, then draft_observations, review \
with diff_observations, publish_observations, and confirm delivery with verify_observations. \
Synthetic monitors send a request to a public endpoint on a schedule: check one with \
test_synthetic_monitor before create_synthetic_monitor. \
Secrets you pass in arguments (a Slack bot_token, a webhook's hmac_secret, a PagerDuty \
routing_key, a synthetic monitor's header value) reach your model provider with the call; answers always show them as ********, and a \
destination sent back as read keeps its stored secrets.";

/// The endpoint's settings.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Browser origins that may call the endpoint, each as [`origin`] writes it. A request whose
    /// `Origin` header names any other is refused with 403; with none listed, every request that
    /// carries one is.
    pub allowed_origins: Vec<String>,
    /// The largest request body, the API's own limit.
    pub max_body_bytes: usize,
    /// How many requests the endpoint serves at once; one more is refused with 503 before its key
    /// is read. The endpoint's own limit, the size of the API's: a tool's call to its route then
    /// takes one of the API's own places, so a limit of one still runs one tool.
    pub max_in_flight: usize,
    /// How long one request may run, its key's check and its tool's route included; then it is
    /// stopped with 503.
    pub request_timeout: Duration,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            allowed_origins: Vec::new(),
            max_body_bytes: 4 * 1024 * 1024,
            max_in_flight: 512,
            request_timeout: Duration::from_secs(60),
        }
    }
}

/// An origin as the endpoint compares them (RFC 6454): `scheme://host:port`, in lowercase, with the
/// port written out (80 for `http`, 443 for `https` when the text leaves it out). `None` for text
/// that is no origin: without a scheme or a host, or with a user, a path or a query.
pub fn origin(text: &str) -> Option<String> {
    let uri = http::Uri::try_from(text.trim()).ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let authority = uri.authority()?;
    let bare = uri
        .path_and_query()
        .is_none_or(|rest| rest.as_str().is_empty() || rest.as_str() == "/");
    if !bare || authority.as_str().contains('@') || authority.host().is_empty() {
        return None;
    }
    let host = authority.host().to_ascii_lowercase();
    let port = authority.port_u16().or(match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    });
    Some(match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

/// The endpoint, at [`PATH`]: tools that call `api` (the API's router) signed in by `sign_in`, the
/// one the API's router signs its requests in with. Origins that [`origin`] does not read are left
/// out; the server's settings refuse them before this.
pub fn router(api: Router, sign_in: impl SignIn, config: McpConfig) -> Router {
    let state = Arc::new(Tools {
        api,
        catalog: tools::catalog(),
    });
    let origins: Vec<String> = config
        .allowed_origins
        .iter()
        .filter_map(|text| origin(text))
        .collect();
    // The SDK's own checks agree with the guard's: the same origins, each with its port.
    let transport = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .with_max_request_body_bytes(config.max_body_bytes)
        .disable_allowed_hosts()
        .with_allowed_origins(origins.clone())
        .enforce_origin_validation();
    let service = StreamableHttpService::new(
        move || Ok(Handler(state.clone())),
        Arc::new(NeverSessionManager::default()),
        transport,
    );
    let guard = Arc::new(Guard {
        sign_in: Box::new(sign_in),
        allowed_origins: origins,
    });
    let admission = Arc::new(Admission {
        in_flight: Arc::new(Semaphore::new(config.max_in_flight.max(1))),
        timeout: config.request_timeout,
    });
    Router::new()
        .route_service(PATH, service)
        .layer(middleware::from_fn_with_state(guard, admit))
        .layer(middleware::from_fn_with_state(admission, bounded))
}

// ── How much may run ──

struct Admission {
    in_flight: Arc<Semaphore>,
    timeout: Duration,
}

/// The endpoint's own place and deadline, before anything else: a request that finds no free place
/// is refused at once, and one that runs past the deadline is stopped, its key's check included,
/// so a slow key store holds no more requests or connections than the limit allows.
async fn bounded(
    State(admission): State<Arc<Admission>>,
    request: Request,
    next: Next,
) -> Response {
    let Ok(_place) = admission.in_flight.clone().try_acquire_owned() else {
        let mut busy = refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Struct is busy. Retry later.",
        );
        busy.headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from_static("1"));
        return busy;
    };
    match tokio::time::timeout(admission.timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => refusal(StatusCode::SERVICE_UNAVAILABLE, "Request timed out"),
    }
}

// ── Who may call ──

const INGEST_REFUSED: &str = "An ingest key sends telemetry and reads Observation configuration; \
the MCP server takes the administrator key or an API key.";

struct Guard {
    sign_in: Box<dyn SignIn>,
    allowed_origins: Vec<String>,
}

/// A refusal before the protocol is read: an HTTP status with a JSON-RPC error that has no id.
fn refusal(status: StatusCode, message: &str) -> Response {
    let body = json!({
        "jsonrpc": "2.0",
        "error": {"code": -32001, "message": message}
    });
    let mut response = (status, axum::Json(body)).into_response();
    if status == StatusCode::UNAUTHORIZED {
        response
            .headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    response
}

/// The origin check, then the key. A request from a listed origin gets the headers that let its
/// browser read the answer, and its browser's preflight (`OPTIONS`, which carries no key) is
/// answered here.
async fn admit(State(guard): State<Arc<Guard>>, request: Request, next: Next) -> Response {
    let Some(sent) = request.headers().get(ORIGIN).cloned() else {
        return signed_in(&guard, request, next).await;
    };
    let named = sent.to_str().ok().and_then(origin);
    if !named.is_some_and(|named| guard.allowed_origins.contains(&named)) {
        return refusal(
            StatusCode::FORBIDDEN,
            "This origin may not call Struct's MCP server (STRUCT_MCP_ALLOWED_ORIGINS).",
        );
    }
    let mut response = if request.method() == Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST"),
        );
        if let Some(asked) = request.headers().get(ACCESS_CONTROL_REQUEST_HEADERS) {
            headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, asked.clone());
        }
        headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
        response
    } else {
        signed_in(&guard, request, next).await
    };
    response
        .headers_mut()
        .insert(ACCESS_CONTROL_ALLOW_ORIGIN, sent);
    response
        .headers_mut()
        .append(VARY, HeaderValue::from_static("Origin"));
    response
}

/// The key: an administrator key or an API key, whose caller goes on in the request's extensions.
async fn signed_in(guard: &Guard, request: Request, next: Next) -> Response {
    let presented = bearer(request.headers().get(AUTHORIZATION)).map(KeyKind::of_presented);
    match presented {
        None => {
            return refusal(
                StatusCode::UNAUTHORIZED,
                "Give the administrator key or an API key in Authorization: Bearer <key>.",
            )
        }
        Some(Some(KeyKind::Ingest)) => return refusal(StatusCode::FORBIDDEN, INGEST_REFUSED),
        Some(_) => {}
    }
    let Some(route) = route_for(&Method::GET, "/api/me") else {
        return refusal(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    let (mut parts, body) = request.into_parts();
    let caller = match guard.sign_in.sign_in(route, &parts).await {
        Ok(signed) => signed.caller,
        Err(error) => return error.into_response(),
    };
    let caller = match caller {
        None => {
            return refusal(
                StatusCode::UNAUTHORIZED,
                "Give the administrator key or an API key in Authorization: Bearer <key>.",
            )
        }
        Some(Caller::IngestKey { .. }) => return refusal(StatusCode::FORBIDDEN, INGEST_REFUSED),
        Some(caller) => caller,
    };
    parts.extensions.insert(caller);
    next.run(Request::from_parts(parts, body)).await
}

// ── The protocol's handler ──

struct Tools {
    api: Router,
    catalog: Vec<ToolDef>,
}

#[derive(Clone)]
struct Handler(Arc<Tools>);

/// The HTTP request a protocol request came in, which carries the caller.
fn http_parts(context: &RequestContext<RoleServer>) -> Option<&http::request::Parts> {
    context.extensions.get::<http::request::Parts>()
}

/// Whether `caller` may call every route `definition` calls.
fn may_call(definition: &ToolDef, caller: &Caller) -> bool {
    definition.routes().into_iter().all(|(method, path)| {
        let sample = path
            .split('/')
            .map(|part| if part.starts_with('{') { "x" } else { part })
            .collect::<Vec<_>>()
            .join("/");
        route_for(method, &sample)
            .is_some_and(|route| auth::authorize(route.credential(), caller).is_ok())
    })
}

/// A tool as `tools/list` shows it, with the hosted service's hints for the same tool.
fn described(definition: &ToolDef) -> Tool {
    let schema = match &definition.schema {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    let read_only = definition.hints.contains(&Hint::ReadOnly);
    Tool::new(definition.name, definition.description, schema).with_annotations(
        ToolAnnotations::new()
            .read_only(read_only)
            .destructive(definition.hints.contains(&Hint::Destructive))
            .idempotent(read_only || definition.hints.contains(&Hint::Idempotent))
            .open_world(definition.hints.contains(&Hint::OpenWorld)),
    )
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("struct", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.0
            .catalog
            .iter()
            .find(|definition| definition.name == name)
            .map(described)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let caller = http_parts(&context).and_then(|parts| parts.extensions.get::<Caller>());
        let tools = self
            .0
            .catalog
            .iter()
            .filter(|definition| caller.is_some_and(|caller| may_call(definition, caller)))
            .map(described)
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(definition) = self.0.catalog.iter().find(|d| d.name == request.name) else {
            return Err(ErrorData::invalid_params(
                format!("No tool named {}.", request.name),
                None,
            ));
        };
        let Some(parts) = http_parts(&context) else {
            return Err(ErrorData::internal_error(
                "The request has no HTTP parts.",
                None,
            ));
        };
        let arguments = request.arguments.unwrap_or_default();
        let call = match build(definition, &arguments, parts) {
            Ok(call) => call,
            Err(problem) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(problem)]).into())
            }
        };
        let started = std::time::Instant::now();
        let response = match self.0.api.clone().oneshot(call).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let status = response.status();
        let result = answer(response).await;
        tracing::info!(
            target: "struct_mcp",
            tool = definition.name,
            status = status.as_u16(),
            duration_ms = started.elapsed().as_secs_f64() * 1000.0,
            "tool call"
        );
        Ok(result.into())
    }
}

// ── A tool's call, and its answer ──

/// The text of an argument that goes into a URL.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// One path segment, percent-encoded.
fn segment(text: &str) -> String {
    form_urlencoded::byte_serialize(text.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// The in-process request a tool's call makes: the route its arguments pick, with the arguments
/// where the route reads them, the caller's own key, and `via=mcp`.
fn build(
    definition: &ToolDef,
    arguments: &Map<String, Value>,
    parts: &http::request::Parts,
) -> Result<Request, String> {
    let (method, template, query_arguments, body_kind) = match &definition.alternates {
        None => (
            &definition.method,
            definition.path,
            definition.query,
            definition.body,
        ),
        Some(alternates) => match (alternates.pick)(arguments)? {
            None => (
                &definition.method,
                definition.path,
                definition.query,
                definition.body,
            ),
            Some(index) => {
                let route = &alternates.routes[index];
                (&route.method, route.path, route.query, route.body)
            }
        },
    };
    let parameters = tools::path_parameters(template);
    let mut path = String::new();
    for part in template.split('/').skip(1) {
        path.push('/');
        match part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
            Some(name) => {
                let value = arguments
                    .get(name)
                    .and_then(text_of)
                    .filter(|text| !text.trim().is_empty())
                    .ok_or_else(|| format!("{} needs {name}.", definition.name))?;
                path.push_str(&segment(value.trim()));
            }
            None => path.push_str(part),
        }
    }
    // The API decodes the whole path before it finds the route, so an ID that holds a `/`, or one
    // that is a word of another route's path, could reach that route: refused here.
    if route_for(method, &path).map(|route| route.template) != Some(template) {
        return Err(format!(
            "{} takes IDs as the API gives them: {} is not one.",
            definition.name,
            parameters
                .iter()
                .map(|name| format!(
                    "{name} {:?}",
                    arguments.get(*name).and_then(text_of).unwrap_or_default()
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut query = form_urlencoded::Serializer::new(String::new());
    let mut any = false;
    for (argument, parameter) in query_arguments {
        let values = match arguments.get(*argument) {
            Some(Value::Array(items)) => items.iter().filter_map(text_of).collect(),
            Some(value) => text_of(value).into_iter().collect(),
            None => Vec::new(),
        };
        for value in values {
            query.append_pair(parameter, &value);
            any = true;
        }
    }
    if any {
        path.push('?');
        path.push_str(&query.finish());
    }
    let body = match body_kind {
        ToolBody::None => None,
        ToolBody::Argument(name) => Some(
            arguments
                .get(name)
                .filter(|value| value.is_object())
                .cloned()
                .ok_or_else(|| format!("{} needs {name}, an object.", definition.name))?,
        ),
        ToolBody::Rest | ToolBody::Shaped(_) => {
            let used: Vec<&str> = parameters
                .iter()
                .copied()
                .chain(query_arguments.iter().map(|(argument, _)| *argument))
                .collect();
            let rest: Map<String, Value> = arguments
                .iter()
                .filter(|(key, _)| !used.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            Some(Value::Object(match body_kind {
                ToolBody::Shaped(shape) => shape(rest),
                _ => rest,
            }))
        }
    };
    let mut builder = http::Request::builder()
        .method(method.clone())
        .uri(&path)
        .header(HOST, "localhost");
    if let Some(authorization) = parts.headers.get(AUTHORIZATION) {
        builder = builder.header(AUTHORIZATION, authorization);
    }
    let request = match body {
        Some(body) => builder
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => builder.body(Body::empty()),
    };
    let mut request = request.map_err(|_| format!("{} could not be sent.", definition.name))?;
    request.extensions_mut().insert(VIA);
    Ok(request)
}

/// The route's answer as the tool's result: its JSON, or its refusal as a tool error.
async fn answer(response: Response) -> CallToolResult {
    let status = response.status();
    let bytes = match to_bytes(response.into_body(), MAX_ANSWER_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return CallToolResult::error(vec![ContentBlock::text(
                "The answer was too large to read.",
            )])
        }
    };
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
    if status.is_success() {
        return match parsed {
            Some(value @ Value::Object(_)) => CallToolResult::structured(value),
            Some(value) => CallToolResult::structured(json!({ "result": value })),
            None => CallToolResult::success(vec![ContentBlock::text(format!(
                "Done (HTTP {}).",
                status.as_u16()
            ))]),
        };
    }
    let error =
        parsed.unwrap_or_else(|| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    CallToolResult::structured_error(json!({"status": status.as_u16(), "error": error}))
}
