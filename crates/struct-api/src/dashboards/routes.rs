use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use axum::response::Response;
use chrono::{DateTime, Utc};
use http::header::CACHE_CONTROL;
use http::{HeaderValue, StatusCode};
use serde::Serialize;
use serde_json::Value;
use struct_ql::json::Json;

use super::model::Issue;
use super::service::{
    DashboardCaller, DashboardError, Dashboards, InstallationNames, ListRequest, Names,
    SaveRequest, ADMIN_USER_ID,
};
use crate::auth::Caller;
use crate::error::{json_response, ApiError};
use crate::observations::model::ObservationActor;
use crate::observations::request::input_free_error;
use crate::server::{Ctx, HandlerFuture};
use crate::store::dashboards::DashboardRecord;
use crate::store::StoreError;
use crate::validation::{
    self, expected_values, field, query_bool, query_int, query_literal, query_values, Issues, Path,
};

const VISIBILITIES: [&str; 2] = ["private", "team"];
const IDEMPOTENCY_KEY_PATTERN: &str = r"^[^\x00]+$";
const HOME_ID_PATTERN: &str = "^[a-z0-9][a-z0-9_-]{0,63}$";

/// The caller as the dashboard rules see it. Administrator rights come only from the
/// administrator key; nothing else is taken for one.
pub fn dashboard_caller(caller: &Caller) -> DashboardCaller {
    match caller {
        Caller::Admin { .. } => DashboardCaller {
            actor: ObservationActor {
                kind: "person".into(),
                channel: "api".into(),
                user_id: Some(ADMIN_USER_ID.into()),
                ..ObservationActor::default()
            },
            is_admin: true,
        },
        Caller::Vouched(vouched) => DashboardCaller {
            actor: vouched.observation_actor.clone(),
            is_admin: vouched.admin,
        },
        other => DashboardCaller {
            actor: other.observation_actor(),
            is_admin: false,
        },
    }
}

fn caller(ctx: &Ctx) -> Result<DashboardCaller, ApiError> {
    ctx.caller().map(dashboard_caller)
}

/// The names views show: the ones the dashboards were given, else the installation's.
fn names<'a>(ctx: &'a Ctx, dashboards: &'a Dashboards) -> ServedNames<'a> {
    match dashboards.names() {
        Some(given) => ServedNames::Given(given.as_ref()),
        None => ServedNames::Installation(InstallationNames {
            keys: ctx.app.store(),
            now: ctx.app.clock().now(),
        }),
    }
}

enum ServedNames<'a> {
    Given(&'a dyn Names),
    Installation(InstallationNames<'a>),
}

#[async_trait]
impl Names for ServedNames<'_> {
    async fn people(
        &self,
        user_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        match self {
            ServedNames::Given(names) => names.people(user_ids).await,
            ServedNames::Installation(names) => names.people(user_ids).await,
        }
    }

    async fn keys(
        &self,
        key_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        match self {
            ServedNames::Given(names) => names.keys(key_ids).await,
            ServedNames::Installation(names) => names.keys(key_ids).await,
        }
    }
}

fn now(ctx: &Ctx) -> DateTime<Utc> {
    ctx.app.clock().now()
}

fn answer<T: Serialize>(status: StatusCode, body: &T) -> Result<Response, ApiError> {
    let mut response = json_response(status, body);
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    Ok(response)
}

#[derive(Serialize)]
struct Typed<'a> {
    code: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct Invalid<'a> {
    code: &'a str,
    message: &'a str,
    errors: &'a [Issue],
    warnings: &'a [Issue],
}

#[derive(Serialize)]
struct Envelope<T> {
    detail: T,
}

fn typed(status: StatusCode, code: &str, message: &str) -> Result<Response, ApiError> {
    Ok(json_response(
        status,
        &Envelope {
            detail: Typed { code, message },
        },
    ))
}

pub fn refusal(error: DashboardError) -> Result<Response, ApiError> {
    match error {
        DashboardError::NotFound => typed(
            StatusCode::NOT_FOUND,
            "dashboard_not_found",
            "Dashboard not found",
        ),
        DashboardError::Invalid { errors, warnings } => Ok(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            &Envelope {
                detail: Invalid {
                    code: "dashboard_invalid",
                    message:
                        "The dashboard has problems; nothing was saved. Fix each one and try again.",
                    errors: &errors,
                    warnings: &warnings,
                },
            },
        )),
        DashboardError::Conflict(message) => {
            typed(StatusCode::CONFLICT, "dashboard_conflict", &message)
        }
        DashboardError::Forbidden(message) => {
            typed(StatusCode::FORBIDDEN, "dashboard_forbidden", &message)
        }
        DashboardError::TooLarge(message) => typed(
            StatusCode::PAYLOAD_TOO_LARGE,
            "dashboard_too_large",
            &message,
        ),
        DashboardError::InvalidCursor => typed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_cursor",
            "Invalid cursor",
        ),
        DashboardError::Private(message) => typed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "dashboard_private",
            &message,
        ),
        DashboardError::Store(error) => {
            tracing::error!(%error, "a dashboard store read or write failed");
            Err(ApiError::internal())
        }
    }
}

fn invalid_request(message: &str) -> Result<Response, ApiError> {
    typed(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", message)
}

/// 422 for request problems, written without the input.
fn problems(issues: Issues) -> Result<Response, ApiError> {
    Ok(input_free_error(ApiError::validation(issues.into_vec())))
}

fn audit(action: &str, dashboard: &DashboardRecord, caller: &DashboardCaller, channel: &str) {
    tracing::info!(target: "struct_api::audit", action, dashboard_id = %dashboard.id, slug = %dashboard.slug, version = dashboard.latest_version, visibility = %dashboard.visibility, panel_count = dashboard.panel_count, actor = %caller.identity(), channel, "dashboard change");
}

// ── Request values ──

fn int_text(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let whole = match trimmed.split_once('.') {
        Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => whole,
        Some(_) => return None,
        None => trimmed,
    };
    let (negative, digits) = match whole.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, whole.strip_prefix('+').unwrap_or(whole)),
    };
    let grouped = digits
        .split('_')
        .all(|group| !group.is_empty() && group.bytes().all(|b| b.is_ascii_digit()));
    if !grouped {
        return None;
    }
    let plain: String = digits.chars().filter(|c| *c != '_').collect();
    Some(match plain.parse::<i64>() {
        Ok(n) if negative => -n,
        Ok(n) => n,
        Err(_) if negative => i64::MIN,
        Err(_) => i64::MAX,
    })
}

fn at_least_one(issues: &mut Issues, at: &Path, input: &Value, number: i64) -> Option<i32> {
    if number < 1 {
        issues.push(
            "greater_than_equal",
            at,
            "Input should be greater than or equal to 1",
            input.clone(),
            Some(serde_json::json!({ "ge": 1 })),
        );
        return None;
    }
    Some(i32::try_from(number).unwrap_or(i32::MAX))
}

fn body_version(issues: &mut Issues, at: &Path, value: &Value) -> Option<i32> {
    let number = match value {
        Value::Bool(flag) => i64::from(*flag),
        Value::Number(number) => match number.as_i64() {
            Some(n) => n,
            None if number.as_u64().is_some() => i64::MAX,
            None => {
                let float = number.as_f64().unwrap_or(f64::NAN);
                if float.fract() != 0.0 {
                    issues.push(
                        "int_from_float",
                        at,
                        "Input should be a valid integer, got a number with a fractional part",
                        value.clone(),
                        None,
                    );
                    return None;
                }
                float as i64
            }
        },
        Value::String(text) => match int_text(text) {
            Some(n) => n,
            None => {
                issues.push(
                    "int_parsing",
                    at,
                    "Input should be a valid integer, unable to parse string as an integer",
                    value.clone(),
                    None,
                );
                return None;
            }
        },
        other => {
            issues.push(
                "int_type",
                at,
                "Input should be a valid integer",
                other.clone(),
                None,
            );
            return None;
        }
    };
    at_least_one(issues, at, value, number)
}

/// A path parameter of at least 1.
fn path_version(issues: &mut Issues, name: &str, raw: &str) -> Option<i32> {
    let at = Path::path_parameter(name);
    let input = Value::String(raw.to_owned());
    match int_text(raw) {
        Some(number) => at_least_one(issues, &at, &input, number),
        None => {
            issues.push(
                "int_parsing",
                &at,
                "Input should be a valid integer, unable to parse string as an integer",
                input,
                None,
            );
            None
        }
    }
}

fn optional_query_version(
    issues: &mut Issues,
    name: &str,
    values: &std::collections::HashMap<String, String>,
) -> Option<i32> {
    values
        .contains_key(name)
        .then(|| query_int(issues, name, values, 1, Some(1), None))
        .map(|n| i32::try_from(n).unwrap_or(i32::MAX))
}

fn query_text(
    issues: &mut Issues,
    name: &str,
    values: &std::collections::HashMap<String, String>,
    max: usize,
) -> Option<String> {
    let raw = values.get(name)?;
    validation::string(
        issues,
        &Path::query(name),
        &Value::String(raw.clone()),
        Some(1),
        Some(max),
    )
}

fn lax_bool(issues: &mut Issues, at: &Path, value: &Value) -> bool {
    let parsed = match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => None,
        },
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    };
    if parsed.is_none() {
        let (kind, msg) = match value {
            Value::Number(_) | Value::String(_) => (
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            ),
            _ => ("bool_type", "Input should be a valid boolean"),
        };
        issues.push(kind, at, msg, value.clone(), None);
    }
    parsed.unwrap_or(false)
}

fn literal(issues: &mut Issues, at: &Path, value: &Value, allowed: &[&str]) -> Option<String> {
    match value {
        Value::String(text) if allowed.contains(&text.as_str()) => Some(text.clone()),
        other => {
            let expected = expected_values(allowed);
            issues.push(
                "literal_error",
                at,
                format!("Input should be {expected}"),
                other.clone(),
                Some(serde_json::json!({ "expected": expected })),
            );
            None
        }
    }
}

/// The request body's object, or why there is none.
fn body<'a>(issues: &mut Issues, ctx: &'a Ctx) -> Option<&'a Value> {
    match &ctx.body {
        None => {
            issues.missing(&Path::body(), Value::Null);
            None
        }
        Some(value) => validation::object(issues, &Path::body(), value).map(|_| value),
    }
}

fn optional<'a>(body: &'a Value, alias: &'a str, name: &'a str) -> Option<(Path, &'a Value)> {
    let object = body.as_object()?;
    field(object, alias, name)
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (Path::body().key(key), value))
}

fn idempotency_key(issues: &mut Issues, body: &Value) -> Option<String> {
    let (at, value) = optional(body, "idempotencyKey", "idempotency_key")?;
    let key = validation::string(issues, &at, value, Some(1), Some(128))?;
    if key.contains('\0') {
        issues.push(
            "string_pattern_mismatch",
            &at,
            format!("String should match pattern '{IDEMPOTENCY_KEY_PATTERN}'"),
            value.clone(),
            Some(serde_json::json!({ "pattern": IDEMPOTENCY_KEY_PATTERN })),
        );
        return None;
    }
    Some(key)
}

fn dry_run(issues: &mut Issues, body: &Value) -> bool {
    match body
        .as_object()
        .and_then(|object| field(object, "dryRun", "dry_run"))
    {
        Some((key, value)) => lax_bool(issues, &Path::body().key(key), value),
        None => false,
    }
}

fn expected_version(issues: &mut Issues, body: &Value) -> Option<i32> {
    let (at, value) = validation::required(
        issues,
        &Path::body(),
        body,
        "expectedVersion",
        "expected_version",
    )?;
    body_version(issues, &at, value)
}

fn document(issues: &mut Issues, body: &Value) -> Option<String> {
    let (at, value) = validation::required(issues, &Path::body(), body, "document", "document")?;
    validation::string(issues, &at, value, None, None)
}

fn aware_datetime(issues: &mut Issues, at: &Path, value: &Value) -> Option<DateTime<Utc>> {
    let parsed = validation::datetime(issues, at, value)?;
    if let Value::String(text) = value {
        let numeric = text.trim().parse::<f64>().is_ok();
        let rest = text.get(10..).unwrap_or("");
        let offset =
            rest.contains(['Z', 'z', '+']) || rest.get(1..).is_some_and(|r| r.contains('-'));
        if !numeric && !offset {
            issues.push(
                "timezone_aware",
                at,
                "Input should have timezone info",
                value.clone(),
                None,
            );
            return None;
        }
    }
    Some(parsed)
}

/// PostgreSQL text can't hold NUL: binding one would fail as a 500.
fn nul_in(name: &str, value: Option<&str>) -> Option<Result<Response, ApiError>> {
    value
        .is_some_and(|value| value.contains('\0'))
        .then(|| invalid_request(&format!("{name} cannot contain NUL characters")))
}

macro_rules! done {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => return refusal(error),
        }
    };
}

// ── Handlers ──

/// `GET /dashboards`: the dashboards the caller can read, newest change first.
pub async fn list(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    list_for(
        &dashboards,
        &caller,
        &names(&ctx, &dashboards),
        ctx.query.as_deref(),
        now(&ctx),
    )
    .await
}

/// List for an authorized reader. The caller supplies its scoped store, actor and names.
pub async fn list_for(
    dashboards: &Dashboards,
    caller: &DashboardCaller,
    names: &dyn Names,
    query: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Response, ApiError> {
    let values = query_values(query);
    let mut issues = Issues::new();
    let search = query_text(&mut issues, "search", &values, 200);
    let folder = query_text(&mut issues, "folder", &values, 120);
    let visibility = values
        .contains_key("visibility")
        .then(|| query_literal(&mut issues, "visibility", &values, &VISIBILITIES, None))
        .flatten();
    let deleted = query_bool(&mut issues, "deleted", &values, false);
    let cursor = query_text(&mut issues, "cursor", &values, 512);
    let limit = query_int(&mut issues, "limit", &values, 25, Some(1), Some(100));
    let no_folder = query_bool(&mut issues, "noFolder", &values, false);
    if !issues.is_empty() {
        return problems(issues);
    }
    // `q` is checked only when it supplies the search.
    let search = match (search, values.get("q")) {
        (Some(search), _) => Some(search),
        (None, Some(_)) => {
            let q = query_text(&mut issues, "q", &values, 200);
            if !issues.is_empty() {
                return problems(issues);
            }
            q
        }
        (None, None) => None,
    };
    if let Some(refused) =
        nul_in("search", search.as_deref()).or_else(|| nul_in("folder", folder.as_deref()))
    {
        return refused;
    }
    if no_folder && folder.is_some() {
        return invalid_request("Send folder or noFolder, not both");
    }
    let request = ListRequest {
        search,
        folder,
        visibility,
        deleted,
        cursor,
        limit,
        no_folder,
    };
    let list = done!(dashboards.list(names, caller, request, now).await);
    answer(StatusCode::OK, &list)
}

/// `POST /dashboards`: check a new dashboard, run its panels and save it as version 1.
pub async fn create(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let mut issues = Issues::new();
    let Some(body) = body(&mut issues, &ctx) else {
        return problems(issues);
    };
    let document = document(&mut issues, body);
    let visibility = optional(body, "visibility", "visibility")
        .and_then(|(at, value)| literal(&mut issues, &at, value, &VISIBILITIES));
    let key = idempotency_key(&mut issues, body);
    let dry_run = dry_run(&mut issues, body);
    if !issues.is_empty() {
        return problems(issues);
    }
    let request = SaveRequest {
        document: document.unwrap_or_default(),
        visibility,
        expected_version: 0,
        idempotency_key: key,
        dry_run,
    };
    let (result, saved) = done!(
        dashboards
            .create(&names(&ctx, &dashboards), &caller, request, now(&ctx))
            .await
    );
    if let Some(dashboard) = &saved {
        audit("create", dashboard, &caller, ctx.channel);
    }
    let status = if result.dry_run || !result.changed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    answer(status, &result)
}

/// `GET /dashboards/{dashboard_id}`: a dashboard by id or slug, at its latest version or `version`.
pub async fn get(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    get_for(
        &dashboards,
        &caller,
        &names(&ctx, &dashboards),
        ctx.param("dashboard_id"),
        ctx.query.as_deref(),
    )
    .await
}

/// Detail for an authorized reader, with the decoded id or slug and the original query string.
pub async fn get_for(
    dashboards: &Dashboards,
    caller: &DashboardCaller,
    names: &dyn Names,
    id: &str,
    query: Option<&str>,
) -> Result<Response, ApiError> {
    let values = query_values(query);
    let mut issues = Issues::new();
    let version = optional_query_version(&mut issues, "version", &values);
    if !issues.is_empty() {
        return problems(issues);
    }
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let detail = done!(dashboards.get(names, caller, id, version).await);
    answer(StatusCode::OK, &detail)
}

/// `PUT /dashboards/{dashboard_id}`: replace the whole document as a new version.
pub async fn update(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let mut issues = Issues::new();
    let Some(body) = body(&mut issues, &ctx) else {
        return problems(issues);
    };
    let document = document(&mut issues, body);
    let expected = expected_version(&mut issues, body);
    let key = idempotency_key(&mut issues, body);
    let dry_run = dry_run(&mut issues, body);
    if !issues.is_empty() {
        return problems(issues);
    }
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let request = SaveRequest {
        document: document.unwrap_or_default(),
        visibility: None,
        expected_version: expected.unwrap_or(1),
        idempotency_key: key,
        dry_run,
    };
    let (result, saved) = done!(
        dashboards
            .update(&names(&ctx, &dashboards), &caller, id, request, now(&ctx))
            .await
    );
    if let Some(dashboard) = &saved {
        audit("update", dashboard, &caller, ctx.channel);
    }
    answer(StatusCode::OK, &result)
}

/// `PUT /dashboards/{dashboard_id}/panels/{panel_id}`: replace one panel as a new version.
pub async fn update_panel(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let mut issues = Issues::new();
    let Some(body) = body(&mut issues, &ctx) else {
        return problems(issues);
    };
    let panel_found = validation::required(&mut issues, &Path::body(), body, "panel", "panel");
    let panel_key = match panel_found {
        Some((at, Value::Object(_))) => Some(at),
        Some((at, value)) => {
            issues.push(
                "dict_type",
                &at,
                "Input should be a valid dictionary",
                value.clone(),
                None,
            );
            None
        }
        None => None,
    };
    let expected = expected_version(&mut issues, body);
    let key = idempotency_key(&mut issues, body);
    let dry_run = dry_run(&mut issues, body);
    if !issues.is_empty() || panel_key.is_none() {
        return problems(issues);
    }
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    // The panel as the request wrote it: its keys in order, its numbers as written.
    let raw = String::from_utf8_lossy(&ctx.raw_body);
    let Some(panel) = Json::parse(&raw)
        .ok()
        .and_then(|request| request.get("panel").cloned())
    else {
        return invalid_request("The panel can't be read exactly. Send it as plain JSON.");
    };
    let (result, saved) = done!(
        dashboards
            .update_panel(
                &names(&ctx, &dashboards),
                &caller,
                id,
                ctx.param("panel_id"),
                panel,
                expected.unwrap_or(1),
                key,
                dry_run,
                now(&ctx)
            )
            .await
    );
    if let Some(dashboard) = &saved {
        audit("update_panel", dashboard, &caller, ctx.channel);
    }
    answer(StatusCode::OK, &result)
}

/// `GET /dashboards/{dashboard_id}/versions`: versions newest first.
pub async fn versions(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let values = query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let before = optional_query_version(&mut issues, "before", &values);
    let limit = query_int(&mut issues, "limit", &values, 25, Some(1), Some(100));
    if !issues.is_empty() {
        return problems(issues);
    }
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let list = done!(
        dashboards
            .versions(&names(&ctx, &dashboards), &caller, id, before, limit)
            .await
    );
    answer(StatusCode::OK, &list)
}

/// `GET /dashboards/{dashboard_id}/versions/{version}`.
pub async fn get_version(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let mut issues = Issues::new();
    let version = path_version(&mut issues, "version", ctx.param("version"));
    if !issues.is_empty() {
        return problems(issues);
    }
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let detail = done!(
        dashboards
            .get(&names(&ctx, &dashboards), &caller, id, version)
            .await
    );
    answer(StatusCode::OK, &detail)
}

/// `GET /dashboards/{dashboard_id}/diff`: what changed from version `from` to `to` (the latest).
pub async fn diff(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let values = query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let from = if values.contains_key("from") {
        Some(query_int(&mut issues, "from", &values, 1, Some(1), None))
    } else {
        issues.missing(&Path::query("from"), Value::Null);
        None
    };
    let to = optional_query_version(&mut issues, "to", &values);
    if !issues.is_empty() {
        return problems(issues);
    }
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let from = i32::try_from(from.unwrap_or(1)).unwrap_or(i32::MAX);
    let diff = done!(dashboards.diff(&caller, id, from, to).await);
    answer(StatusCode::OK, &diff)
}

/// `POST /dashboards/{dashboard_id}/versions/{version}/restore`: an older version's text as a new
/// version.
pub async fn restore_version(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let mut issues = Issues::new();
    let version = path_version(&mut issues, "version", ctx.param("version"));
    let Some(body) = body(&mut issues, &ctx) else {
        return problems(issues);
    };
    let expected = expected_version(&mut issues, body);
    let key = idempotency_key(&mut issues, body);
    if !issues.is_empty() {
        return problems(issues);
    }
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let (result, saved) = done!(
        dashboards
            .restore_version(
                &names(&ctx, &dashboards),
                &caller,
                id,
                version.unwrap_or(1),
                expected.unwrap_or(1),
                key,
                now(&ctx)
            )
            .await
    );
    if let Some(dashboard) = &saved {
        audit("restore_version", dashboard, &caller, ctx.channel);
    }
    answer(StatusCode::OK, &result)
}

/// `PUT /dashboards/{dashboard_id}/visibility`: share with the team or make private. The owner only.
pub async fn set_visibility(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let mut issues = Issues::new();
    let Some(body) = body(&mut issues, &ctx) else {
        return problems(issues);
    };
    let visibility =
        validation::required(&mut issues, &Path::body(), body, "visibility", "visibility")
            .and_then(|(at, value)| literal(&mut issues, &at, value, &VISIBILITIES));
    let expected = expected_version(&mut issues, body);
    let updated_at = validation::required(
        &mut issues,
        &Path::body(),
        body,
        "expectedUpdatedAt",
        "expected_updated_at",
    )
    .and_then(|(at, value)| aware_datetime(&mut issues, &at, value));
    if !issues.is_empty() {
        return problems(issues);
    }
    let (Some(visibility), Some(expected), Some(updated_at)) = (visibility, expected, updated_at)
    else {
        return problems(issues);
    };
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let (detail, changed) = done!(
        dashboards
            .set_visibility(
                &names(&ctx, &dashboards),
                &caller,
                id,
                &visibility,
                expected,
                updated_at,
                now(&ctx)
            )
            .await
    );
    if let Some(dashboard) = &changed {
        audit("visibility", dashboard, &caller, ctx.channel);
    }
    answer(StatusCode::OK, &detail)
}

/// `DELETE /dashboards/{dashboard_id}`: the owner, or an administrator for a team dashboard.
pub async fn delete(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let values = query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let expected = if values.contains_key("expectedVersion") {
        Some(query_int(
            &mut issues,
            "expectedVersion",
            &values,
            1,
            Some(1),
            None,
        ))
    } else {
        issues.missing(&Path::query("expectedVersion"), Value::Null);
        None
    };
    if !issues.is_empty() {
        return problems(issues);
    }
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let expected = i32::try_from(expected.unwrap_or(1)).unwrap_or(i32::MAX);
    let (summary, dashboard) = done!(
        dashboards
            .delete(&names(&ctx, &dashboards), &caller, id, expected, now(&ctx))
            .await
    );
    audit("delete", &dashboard, &caller, ctx.channel);
    answer(StatusCode::OK, &summary)
}

/// `POST /dashboards/{dashboard_id}/restore`: undelete, with every version.
pub async fn restore(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let id = ctx.param("dashboard_id");
    if let Some(refused) = nul_in("dashboard_id", Some(id)) {
        return refused;
    }
    let (summary, dashboard) = done!(
        dashboards
            .restore(&names(&ctx, &dashboards), &caller, id, now(&ctx))
            .await
    );
    audit("restore", &dashboard, &caller, ctx.channel);
    answer(StatusCode::OK, &summary)
}

/// `GET /dashboard-home`: the dashboard the app opens on, and whether it was chosen.
pub async fn get_home(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    caller(&ctx)?;
    let home = done!(dashboards.home(&names(&ctx, &dashboards)).await);
    answer(StatusCode::OK, &home)
}

/// `PUT /dashboard-home`: choose a team dashboard as the home, or clear the choice with null.
pub async fn set_home(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let mut issues = Issues::new();
    let Some(body) = body(&mut issues, &ctx) else {
        return problems(issues);
    };
    let chosen = match validation::required(
        &mut issues,
        &Path::body(),
        body,
        "dashboardId",
        "dashboard_id",
    ) {
        Some((_, Value::Null)) | None => None,
        Some((at, value)) => {
            validation::string(&mut issues, &at, value, None, None).and_then(|id| {
                if super::check::is_slug(&id) {
                    Some(id)
                } else {
                    issues.push(
                        "string_pattern_mismatch",
                        &at,
                        format!("String should match pattern '{HOME_ID_PATTERN}'"),
                        value.clone(),
                        Some(serde_json::json!({ "pattern": HOME_ID_PATTERN })),
                    );
                    None
                }
            })
        }
    };
    if !issues.is_empty() {
        return problems(issues);
    }
    let (home, change) = done!(
        dashboards
            .set_home(
                &names(&ctx, &dashboards),
                &caller,
                chosen.as_deref(),
                now(&ctx)
            )
            .await
    );
    if let Some((before, after)) = change {
        tracing::info!(target: "struct_api::audit", action = "home", before = before.as_deref().unwrap_or(""), after = after.as_deref().unwrap_or(""), actor = %caller.identity(), channel = ctx.channel, "dashboard home change");
    }
    answer(StatusCode::OK, &home)
}

/// `GET /dashboard-folders`: the folders of the dashboards the caller can read.
pub async fn list_folders(ctx: Ctx, dashboards: Dashboards) -> Result<Response, ApiError> {
    let caller = caller(&ctx)?;
    let folders = done!(dashboards.folders(&caller).await);
    answer(StatusCode::OK, &folders)
}

/// `GET /dashboard-schema`: the JSON Schema every saved dashboard follows, whole.
pub async fn get_schema(ctx: Ctx, _dashboards: Dashboards) -> Result<Response, ApiError> {
    #[derive(Serialize)]
    struct Schema {
        schema: &'static Value,
    }
    caller(&ctx)?;
    let schema = super::check::schema::published();
    answer(StatusCode::OK, &Schema { schema })
}

/// The dashboard service a request is served from; a server built without one answers 500.
fn served(ctx: &Ctx) -> Result<Dashboards, ApiError> {
    ctx.app.dashboards().cloned().ok_or_else(|| {
        tracing::error!("dashboards are not configured: the server was built without their store");
        ApiError::internal()
    })
}

/// The handlers the router registers: each route above, over the request's dashboard service.
pub(crate) mod handlers {
    use super::*;

    macro_rules! handler {
        ($($name:ident),* $(,)?) => {
            $(
                pub(crate) fn $name(ctx: Ctx) -> HandlerFuture {
                    Box::pin(async move {
                        let dashboards = served(&ctx)?;
                        super::$name(ctx, dashboards).await
                    })
                }
            )*
        };
    }

    handler!(
        list,
        create,
        get,
        update,
        update_panel,
        versions,
        get_version,
        diff,
        restore_version,
        set_visibility,
        delete,
        restore,
        get_home,
        set_home,
        list_folders,
        get_schema,
    );
}
