//! `POST /monitors/evaluations/latest/query`: each monitor's latest stored check, read without
//! running one, as the hosted API answers it (`MonitorEvaluationReadService`).
//!
//! Without a monitor id the answer is an inventory: monitors by id, ten to a page by default, each
//! with its first eight groups. With services, only the monitors that watch one of them, and of
//! each only the groups that bear on them. With a monitor id, that monitor's groups, fifty to a page
//! by default.
//!
//! A monitor is `disabled`, `unsupported` (a source type or template this server does not check),
//! `unevaluated` (no check yet for its current definition), or its latest check's `evaluated`,
//! `no_data` or `error`. A check is fresh until its cadence, the evaluator's allowances for late
//! data and for a slow round, and a minute more for an anomaly (whole per-minute points) have passed
//! since the time it evaluated.
//!
//! Cursors are signed and bound to the installation, the key that asked, the monitor (or the
//! inventory), the services and the page size, and live 60 seconds. A group cursor also holds a
//! fingerprint of what the page was read from: a new check, or a changed definition, ends it
//! (409 `monitor_results_changed`). Group ids are a keyed hash of the monitor, its definition
//! revision and the group's dimensions. Both keys are derived from the installation's ingest-key
//! signing secret.
//!
//! Every answer, refusals included, carries `Cache-Control: private, no-store`. Every refusal of
//! the request's shape is the same 400 `invalid_monitor_evaluation_query`, which never repeats the
//! input. A read that runs out of its two seconds answers no monitors, with `scanLimited`.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use http::{HeaderName, HeaderValue, StatusCode};
use ring::hmac;
use serde::Serialize;
use serde_json::Value;

use crate::error::{json_response, ApiError};
use crate::monitor_catalog::MonitorCatalog;
use crate::server::{Ctx, HandlerFuture};
use crate::store::evaluations::{
    EvaluationRead, EvaluationStore, HeaderRead, MonitorHeader, ReadError, ABSENT_POSITION,
    EMPTY_SERVICE, MISSING_SERVICE,
};
use crate::time::serialize_optional_datetime;

/// The largest body the route reads.
pub(crate) const MAX_REQUEST_BYTES: usize = 32 * 1024;
const BODY_TOO_LARGE: &str = "The request body exceeds 32 KiB.";
const MAX_CURSOR_CHARS: usize = 2048;
const MAX_INVENTORY_PAGE: i64 = 20;
const MAX_GROUP_PAGE: i64 = 100;
const MAX_SERVICES: usize = 100;
const MAX_MONITOR_ID_CHARS: usize = 64;
const DEFAULT_INVENTORY_PAGE: usize = 10;
const DEFAULT_GROUP_PAGE: usize = 50;
/// The groups an inventory shows of each monitor.
const PREVIEW_SIZE: usize = 8;
const CURSOR_TTL_MICROS: i64 = 60_000_000;
/// The whole read's time limit.
const READ_SECONDS: u64 = 2;

/// The outcomes a group shows while its check is current.
const ROW_OUTCOMES: [&str; 3] = ["breach", "clear", "missing"];
/// The limitations an answer names; any other is left out.
const LIMITATIONS: [&str; 4] = [
    "band_learning",
    "band_stale",
    "histogram_series_excluded",
    "each_new_row_more",
];

/// How far behind the evaluator expects its data to be, and how long a round of checks may take:
/// what a check's freshness allows for. The defaults are the evaluator's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EvaluatorTiming {
    /// The data's assumed lag, when its source does not say.
    pub assumed_lag_seconds: f64,
    /// Seconds kept behind the measured lag.
    pub watermark_margin_seconds: f64,
    /// How long an each-new-row monitor's rows may take to arrive.
    pub each_new_row_lag_seconds: f64,
    pub max_round_gap_seconds: f64,
    pub wake_jitter_seconds: f64,
    pub check_cap_seconds: f64,
    pub write_back_budget_seconds: f64,
}

impl Default for EvaluatorTiming {
    fn default() -> Self {
        Self {
            assumed_lag_seconds: 120.0,
            watermark_margin_seconds: 30.0,
            each_new_row_lag_seconds: 30.0,
            max_round_gap_seconds: 5.0,
            wake_jitter_seconds: 0.2,
            check_cap_seconds: 120.0,
            write_back_budget_seconds: 20.0,
        }
    }
}

/// What the route reads: the latest outcomes, and the evaluator's timing.
pub struct Evaluations {
    pub store: std::sync::Arc<dyn EvaluationStore>,
    pub timing: EvaluatorTiming,
}

impl Evaluations {
    pub fn new(store: std::sync::Arc<dyn EvaluationStore>) -> Self {
        Self {
            store,
            timing: EvaluatorTiming::default(),
        }
    }
}

// ── Refusals ──

fn private(mut response: axum::response::Response) -> axum::response::Response {
    response.headers_mut().insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

/// The header every answer of this route carries.
pub(crate) fn cache_header() -> (HeaderName, HeaderValue) {
    (
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    )
}

fn invalid_query() -> ApiError {
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "invalid_monitor_evaluation_query",
        "The monitor evaluation query is invalid.",
    )
}

fn invalid_cursor() -> ApiError {
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "invalid_monitor_evaluation_cursor",
        "The monitor evaluation cursor is invalid.",
    )
}

fn results_changed() -> ApiError {
    ApiError::typed(
        StatusCode::CONFLICT,
        "monitor_results_changed",
        "Monitor results changed. Restart the monitor group query.",
    )
}

/// The answer to a body the route cannot read: one too large, or one that is not JSON.
pub(crate) fn body_error(error: ApiError) -> axum::response::Response {
    use axum::response::IntoResponse;
    let error = if error.status == StatusCode::PAYLOAD_TOO_LARGE {
        ApiError::text(StatusCode::PAYLOAD_TOO_LARGE, BODY_TOO_LARGE)
    } else {
        invalid_query()
    };
    private(error.into_response())
}

// ── The query ──

#[derive(Debug, Default, PartialEq)]
struct Query {
    services: Option<Vec<String>>,
    monitor_id: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

/// `MonitorEvaluationQuery`: strict types, no other fields, either spelling of `monitorId` but
/// not both. `None` for anything it refuses.
fn parse_query(body: Option<&Value>) -> Option<Query> {
    let Value::Object(fields) = body? else {
        return None;
    };
    if fields.contains_key("monitorId") && fields.contains_key("monitor_id") {
        return None;
    }
    let mut query = Query::default();
    for (key, value) in fields {
        match key.as_str() {
            "services" => {
                let Value::Array(items) = value else {
                    return None;
                };
                if items.is_empty() || items.len() > MAX_SERVICES {
                    return None;
                }
                let mut services: Vec<String> = Vec::new();
                for item in items {
                    let name = item.as_str().filter(|name| !name.is_empty())?;
                    if !services.iter().any(|seen| seen == name) {
                        services.push(name.to_owned());
                    }
                }
                query.services = Some(services);
            }
            "monitorId" | "monitor_id" => match value {
                Value::Null => {}
                Value::String(id)
                    if (1..=MAX_MONITOR_ID_CHARS).contains(&chars(id)) && !id.contains('\0') =>
                {
                    query.monitor_id = Some(id.clone());
                }
                _ => return None,
            },
            "cursor" => match value {
                Value::Null => {}
                Value::String(cursor) if (1..=MAX_CURSOR_CHARS).contains(&chars(cursor)) => {
                    query.cursor = Some(cursor.clone());
                }
                _ => return None,
            },
            "limit" => match value {
                Value::Null => {}
                Value::Number(n) => {
                    let limit = n.as_i64().filter(|_| !n.is_f64())?;
                    if !(1..=MAX_GROUP_PAGE).contains(&limit) {
                        return None;
                    }
                    query.limit = Some(limit);
                }
                _ => return None,
            },
            _ => return None,
        }
    }
    if query.limit.is_some_and(|limit| limit > MAX_INVENTORY_PAGE) && query.monitor_id.is_none() {
        return None;
    }
    Some(query)
}

// ── Python's JSON text, for what is signed ──

/// `json.dumps(value, ensure_ascii=True, separators=(",", ":"))`, floats as `repr` writes them.
fn py_json(value: &Value) -> String {
    let mut out = String::new();
    write_py_json(value, &mut out);
    out
}

fn write_py_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) if !n.is_f64() => out.push_str(&i.to_string()),
            (_, Some(u), _) if !n.is_f64() => out.push_str(&u.to_string()),
            (_, _, Some(f)) => out.push_str(&struct_ql::pyfmt::float_repr(f)),
            _ => out.push_str(&n.to_string()),
        },
        Value::String(text) => write_py_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_py_json(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (index, (key, item)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_py_string(key, out);
                out.push(':');
                write_py_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_py_string(text: &str, out: &mut String) {
    use std::fmt::Write;
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// `json.dumps(service, ensure_ascii=True)`: how the projection names a service's scope.
fn service_key(service: &str) -> String {
    let mut out = String::new();
    write_py_string(service, &mut out);
    out
}

/// `datetime.isoformat()` of a UTC time.
fn py_isoformat(at: &DateTime<Utc>) -> String {
    let micros = at.timestamp_subsec_micros();
    let seconds = at.format("%Y-%m-%dT%H:%M:%S");
    if micros == 0 {
        format!("{seconds}+00:00")
    } else {
        format!("{seconds}.{micros:06}+00:00")
    }
}

// ── Keys, cursors and group ids ──

struct Keys {
    cursor: hmac::Key,
    group: hmac::Key,
}

impl Keys {
    /// The hosted API derives both keys from a secret's text; here that text is a hex HMAC of a
    /// fixed label with the installation's ingest-key signing secret.
    fn new(signing_secret: &[u8]) -> Keys {
        let root = hmac::Key::new(hmac::HMAC_SHA256, signing_secret);
        let text = hex(hmac::sign(&root, b"struct monitor evaluation cursors").as_ref());
        let secret = hmac::Key::new(hmac::HMAC_SHA256, text.as_bytes());
        let derive =
            |label: &[u8]| hmac::Key::new(hmac::HMAC_SHA256, hmac::sign(&secret, label).as_ref());
        Keys {
            cursor: derive(b"struct/monitor-evaluation-cursor/v1"),
            group: derive(b"struct/monitor-evaluation-group/v1"),
        }
    }

    fn cursor(&self, scope: &str, payload: &Value) -> String {
        use base64::Engine;
        let body = py_json(payload);
        let mut signed = Vec::with_capacity(scope.len() + 1 + body.len());
        signed.extend_from_slice(scope.as_bytes());
        signed.push(0);
        signed.extend_from_slice(body.as_bytes());
        let mut token = hmac::sign(&self.cursor, &signed).as_ref().to_vec();
        token.extend_from_slice(body.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token)
    }

    /// The payload of a cursor signed for `scope`: `[deadline µs, monitor id]` for an inventory,
    /// `[deadline µs, position, fingerprint]` for a monitor's groups.
    fn decode_cursor(&self, scope: &str, token: &str, group: bool) -> Option<Vec<Value>> {
        use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
        use base64::Engine;
        if !token.is_ascii() {
            return None;
        }
        // Python reads `-_` and `+/` alike, and pads what is missing.
        let mut text: String = token
            .chars()
            .map(|c| match c {
                '-' => '+',
                '_' => '/',
                c => c,
            })
            .collect();
        while !text.len().is_multiple_of(4) {
            text.push('=');
        }
        let engine = GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            GeneralPurposeConfig::new()
                .with_decode_allow_trailing_bits(true)
                .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
        );
        let decoded = engine.decode(text).ok()?;
        if decoded.len() < 32 {
            return None;
        }
        let (signature, body) = decoded.split_at(32);
        let mut signed = Vec::with_capacity(scope.len() + 1 + body.len());
        signed.extend_from_slice(scope.as_bytes());
        signed.push(0);
        signed.extend_from_slice(body);
        hmac::verify(&self.cursor, &signed, signature).ok()?;
        let Value::Array(payload) = serde_json::from_slice::<Value>(body).ok()? else {
            return None;
        };
        let is_int = |value: &Value| value.as_i64().is_some();
        let shape = match group {
            true => {
                payload.len() == 3
                    && is_int(&payload[0])
                    && is_int(&payload[1])
                    && payload[2].is_string()
            }
            false => payload.len() == 2 && is_int(&payload[0]) && payload[1].is_string(),
        };
        shape.then_some(payload)
    }

    fn group_id(&self, installation: &str, header: &MonitorHeader, key: &Value) -> String {
        let raw = Value::Array(vec![
            Value::String(installation.to_owned()),
            Value::String(header.id.clone()),
            Value::String(revision_text(header)),
            key.clone(),
        ]);
        hex(hmac::sign(&self.group, py_json(&raw).as_bytes()).as_ref())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `str(revision)`: a revision's text, or `None`.
fn revision_text(header: &MonitorHeader) -> String {
    header
        .evaluation_revision
        .clone()
        .unwrap_or_else(|| "None".to_owned())
}

// ── A monitor's evidence ──

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Disabled,
    Unsupported,
    Unevaluated,
    Evaluated,
    NoData,
    Error,
}

/// What the answer says about one monitor, worked out from its header (`_MonitorEvidence`).
struct Evidence {
    row: MonitorHeader,
    state: State,
    singleton: Option<String>,
    fresh_until: Option<DateTime<Utc>>,
    policy_seconds: f64,
    freshness: &'static str,
    overflow_until: Option<DateTime<Utc>>,
    available: bool,
    matched: bool,
    relevant: bool,
    unknown: bool,
    missing: bool,
    limitations: Vec<String>,
    positions: Vec<(i64, Option<String>)>,
    expiry_boundaries: Vec<i64>,
    absence_expired: bool,
}

/// The known limitations among `items`, in their order.
fn known_limitations(items: Option<&Value>) -> Vec<String> {
    items
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|item| LIMITATIONS.contains(item))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The services a filter names, and whether every branch names one (`_filter_services`).
fn filter_services(node: &struct_ql::parse::FilterNode) -> (Vec<String>, bool) {
    use struct_ql::parse::{FilterNode, Value as Literal};
    match node {
        FilterNode::And(items) | FilterNode::Or(items) => {
            let branches: Vec<(Vec<String>, bool)> = items.iter().map(filter_services).collect();
            let mut names: Vec<String> = Vec::new();
            for (targets, _) in &branches {
                for name in targets {
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
            }
            let scoped = if matches!(node, FilterNode::Or(_)) {
                branches.iter().all(|(_, restricted)| *restricted)
            } else {
                branches.iter().any(|(_, restricted)| *restricted)
            };
            (names, scoped)
        }
        FilterNode::Cmp {
            key,
            op,
            value: Literal::Str(name),
            negated: false,
        } if key == "service.name" && op == "=" && !name.is_empty() => (vec![name.clone()], true),
        FilterNode::In {
            key,
            values,
            negated: false,
        } if key == "service.name" => {
            let mut names: Vec<String> = Vec::new();
            for value in values {
                if let Literal::Str(name) = value {
                    if !name.is_empty() && !names.contains(name) {
                        names.push(name.clone());
                    }
                }
            }
            let all_named = values
                .iter()
                .all(|value| matches!(value, Literal::Str(name) if names.contains(name)));
            let restricted = !names.is_empty() && all_named;
            (names, restricted)
        }
        _ => (Vec::new(), false),
    }
}

/// The one service every query of a condition requires, if there is one
/// (`condition_service_scope`).
fn condition_service(document: &struct_ql::Monitor) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    let mut every_scoped = true;
    for query in &document.queries {
        let (targets, scoped) = match query.filter_text() {
            Some(filter) => match struct_ql::parse::parse_filter(filter) {
                Ok(node) => filter_services(&node),
                Err(_) => return None,
            },
            None => (Vec::new(), false),
        };
        every_scoped &= scoped;
        for name in targets {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    (names.len() == 1 && every_scoped).then(|| names.remove(0))
}

/// Whether a document's detect reads whole per-minute points (an anomaly).
fn reads_per_minute_points(document: &struct_ql::Monitor) -> bool {
    use struct_ql::contract::{Detect, Leaf};
    match &document.detect {
        Detect::Anomaly(_) => true,
        Detect::Compound(compound) => compound
            .conditions
            .iter()
            .any(|leaf| matches!(leaf, Leaf::Anomaly(_))),
        _ => false,
    }
}

fn json_of(value: &Value) -> Option<struct_ql::Json> {
    struct_ql::Json::parse(&serde_json::to_string(value).ok()?).ok()
}

/// A monitor's condition, as its check runs it: its own or its template's.
fn monitor_document(row: &MonitorHeader) -> Option<struct_ql::Monitor> {
    let source_config = json_of(&row.source_config)?;
    let threshold = json_of(&row.threshold)?;
    let group_by_keys = strings(Some(&row.group_by_keys));
    let source = struct_ql::monitor_presets::monitor_condition_source(
        struct_ql::monitor_presets::MonitorRow {
            source_type: &row.source_type,
            source_config: &source_config,
            threshold: &threshold,
            evaluation_window_seconds: Some(row.evaluation_window_seconds),
            cadence_seconds: Some(row.cadence_seconds),
            group_by_keys: &group_by_keys,
        },
    )
    .ok()?;
    Some(source.document)
}

/// `timedelta(seconds=x)` in microseconds: the fraction rounded half to even.
fn seconds_to_micros(seconds: f64) -> i64 {
    let whole = seconds.trunc();
    let fraction = seconds - whole;
    whole as i64 * 1_000_000 + (fraction * 1e6).round_ties_even() as i64
}

impl Evidence {
    fn new(
        row: MonitorHeader,
        services: &[String],
        now: DateTime<Utc>,
        timing: &EvaluatorTiming,
        catalog: &MonitorCatalog,
    ) -> Result<Evidence, ApiError> {
        let enabled = row.enabled;
        let source = row.source_type.as_str();
        let template_id = row.source_config.get("template_id").and_then(Value::as_str);
        // A template the catalog offers is checked; so is a stored monitor of one it doesn't,
        // which the language still reads as a condition, and whose checks fail, saying so, when
        // the server can't check it.
        let supported = source == "condition"
            || (source == "template"
                && template_id
                    .is_some_and(|id| catalog.is_template(id) || monitor_document(&row).is_some()));
        let mut singleton = None;
        let mut allowance = timing.assumed_lag_seconds + timing.watermark_margin_seconds;
        if enabled && supported {
            let each_new_row = row
                .source_config
                .get("condition")
                .and_then(Value::as_object)
                .and_then(|condition| condition.get("mode"))
                == Some(&Value::String("each_new_row".into()));
            if each_new_row {
                allowance = timing.each_new_row_lag_seconds;
            }
            if let Some(document) = monitor_document(&row) {
                if source == "condition" {
                    singleton = condition_service(&document);
                }
                if reads_per_minute_points(&document) {
                    allowance += 60.0;
                }
            }
        }
        let state = if !enabled {
            State::Disabled
        } else if !supported {
            State::Unsupported
        } else {
            match row.status.as_deref() {
                None => State::Unevaluated,
                Some("evaluated") => State::Evaluated,
                Some("no_data") => State::NoData,
                Some("error") => State::Error,
                Some(other) => {
                    tracing::error!(status = other, monitor = %row.id, "an outcome has a status this read does not know");
                    return Err(ApiError::internal());
                }
            }
        };
        let check_allowance = timing.max_round_gap_seconds
            + timing.wake_jitter_seconds
            + timing.check_cap_seconds
            + timing.write_back_budget_seconds;
        let policy_seconds = row.cadence_seconds as f64 + allowance + check_allowance;
        let effective = match state {
            State::Evaluated | State::NoData => row.evaluated_at,
            _ => None,
        };
        let fresh_until = effective
            .map(|at| at + chrono::Duration::microseconds(seconds_to_micros(policy_seconds)));
        let freshness = match fresh_until {
            None => "unknown",
            Some(until) if now < until => "fresh",
            Some(_) => "stale",
        };
        let available = enabled && supported && row.projection_available;
        let overflow_until = row
            .absent_overflow_at
            .filter(|_| available)
            .map(|at| at + chrono::Duration::seconds(row.group_expiry_seconds));
        let exact = row.exact_match;
        let in_services = |name: &Option<String>| {
            name.as_ref()
                .is_some_and(|name| services.iter().any(|s| s == name))
        };
        let matched =
            enabled && supported && (services.is_empty() || in_services(&singleton) || exact);
        let relevant = enabled
            && (services.is_empty()
                || singleton.is_none()
                || in_services(&singleton)
                || exact
                || row.exact_expired);
        let unknown = relevant
            && (!available
                || row.empty_service
                || (row.missing_service && singleton.is_none())
                || state == State::Error);
        let missing = relevant && supported && row.status.is_some() && !available;
        let mut limitations = if enabled && supported {
            known_limitations(row.limitations.as_ref())
        } else {
            Vec::new()
        };
        if !services.is_empty() && available {
            limitations = if relevant {
                let missing_scope = if singleton.is_none() || in_services(&singleton) {
                    strings(row.missing_service_limitations.as_ref())
                } else {
                    Vec::new()
                };
                let mut all: Vec<String> = strings(row.exact_limitations.as_ref());
                all.extend(missing_scope);
                all.extend(strings(row.empty_service_limitations.as_ref()));
                all.extend(strings(row.unscoped_limitations.as_ref()));
                all.sort();
                all.dedup();
                all.into_iter()
                    .filter(|item| LIMITATIONS.contains(&item.as_str()))
                    .collect()
            } else {
                Vec::new()
            };
        }
        let absence_expired = relevant
            && (row.exact_expired
                || row.unscoped_expired
                || overflow_until.is_some_and(|until| until <= now));
        Ok(Evidence {
            row,
            state,
            singleton,
            fresh_until,
            policy_seconds,
            freshness,
            overflow_until,
            available,
            matched,
            relevant,
            unknown,
            missing,
            limitations,
            positions: Vec::new(),
            expiry_boundaries: Vec::new(),
            absence_expired,
        })
    }

    /// Where this monitor's groups for the services asked for sit (`populate_positions`).
    fn populate_positions(
        &mut self,
        scopes: Option<&Value>,
        services: &[String],
        now_us: i64,
    ) -> Result<(), ApiError> {
        let id = self.row.id.clone();
        let malformed = || {
            tracing::error!(monitor = %id, "an outcome's projection is malformed");
            ApiError::internal()
        };
        let expiry_us = self.row.group_expiry_seconds * 1_000_000;
        let Some(scopes) = scopes.and_then(Value::as_object) else {
            return Ok(());
        };
        for (scope, entry) in scopes {
            let service = if scope == MISSING_SERVICE {
                self.singleton.clone()
            } else if scope == EMPTY_SERVICE {
                None
            } else {
                match serde_json::from_str::<Value>(scope) {
                    Ok(Value::String(name)) => Some(name),
                    _ => return Err(malformed()),
                }
            };
            let include = services.is_empty()
                || service
                    .as_ref()
                    .is_some_and(|name| services.iter().any(|s| s == name));
            let relevant = include || service.is_none();
            let [current, absent] = entry.as_array().map(Vec::as_slice).unwrap_or_default() else {
                return Err(malformed());
            };
            let (Some(current), Some(absent)) = (current.as_array(), absent.as_array()) else {
                return Err(malformed());
            };
            if include {
                for position in current {
                    let position = position.as_i64().ok_or_else(malformed)?;
                    self.positions.push((position, service.clone()));
                }
            }
            for item in absent {
                let [position, since] = item.as_array().map(Vec::as_slice).unwrap_or_default()
                else {
                    return Err(malformed());
                };
                let (Some(position), Some(since)) = (position.as_i64(), since.as_i64()) else {
                    return Err(malformed());
                };
                let boundary = since + expiry_us;
                if boundary <= now_us {
                    self.absence_expired |= relevant;
                    continue;
                }
                if relevant {
                    self.expiry_boundaries.push(boundary);
                }
                if include {
                    self.positions.push((position, service.clone()));
                }
            }
        }
        self.positions.sort();
        Ok(())
    }

    /// What a group cursor binds: a change to any of it ends the cursor (`_fingerprint`).
    fn fingerprint(&self, keys: &Keys) -> String {
        let row = &self.row;
        let time = |at: Option<DateTime<Utc>>| match at {
            Some(at) => Value::String(py_isoformat(&at)),
            None => Value::Null,
        };
        let policy = serde_json::Number::from_f64(self.policy_seconds)
            .map(Value::Number)
            .unwrap_or(Value::Null);
        let payload = Value::Array(vec![
            Value::String(row.id.clone()),
            Value::String(revision_text(row)),
            Value::Bool(row.enabled),
            time(row.check_at),
            time(row.completed_at),
            Value::from(row.group_expiry_seconds),
            policy,
            Value::Bool(self.available),
        ]);
        hex(hmac::sign(&keys.cursor, py_json(&payload).as_bytes()).as_ref())
    }
}

// ── The answer ──

#[derive(Debug, Default, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct Coverage {
    selection_status: &'static str,
    partial: bool,
    unknown_attribution: bool,
    missing_projection: bool,
    evaluation_limited: bool,
    absence_expired: bool,
    absence_overflow: bool,
    aggregate_only: bool,
    scan_limited: bool,
    more_results: bool,
}

impl Coverage {
    /// `_coverage`: how the selection went, from the flags.
    fn of(selected: bool, matched: bool, flags: Coverage) -> Coverage {
        let selection_status = if !selected {
            "unfiltered"
        } else if matched {
            "matched"
        } else if flags.scan_limited || flags.missing_projection || flags.evaluation_limited {
            "incomplete"
        } else if flags.unknown_attribution || flags.absence_overflow {
            "unknown_attribution"
        } else {
            "no_observed_exact_match"
        };
        let partial = flags.unknown_attribution
            || flags.missing_projection
            || flags.evaluation_limited
            || flags.absence_overflow
            || flags.scan_limited
            || flags.more_results;
        Coverage {
            selection_status,
            partial,
            ..flags
        }
    }
}

/// A time as the answer shows a stored group's: `Z` for UTC, else its own offset.
#[derive(Debug, Clone)]
struct StoredTime(chrono::DateTime<chrono::FixedOffset>);

impl Serialize for StoredTime {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let at = &self.0;
        if at.offset().local_minus_utc() == 0 {
            return serializer
                .serialize_str(&crate::time::format_datetime(&at.with_timezone(&Utc)));
        }
        let micros = at.timestamp_subsec_micros();
        let fraction = if micros == 0 {
            String::new()
        } else {
            format!(".{micros:06}")
        };
        serializer.serialize_str(&format!(
            "{}{fraction}{}",
            at.format("%Y-%m-%dT%H:%M:%S"),
            at.format("%:z")
        ))
    }
}

fn stored_time(value: Option<&Value>) -> Result<Option<StoredTime>, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => chrono::DateTime::parse_from_rfc3339(text)
            .map(|at| Some(StoredTime(at)))
            .map_err(|_| {
                tracing::error!("an outcome's group holds a time this read cannot read");
                ApiError::internal()
            }),
        Some(_) => {
            tracing::error!("an outcome's group holds a time that is not text");
            Err(ApiError::internal())
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GroupView {
    group_id: String,
    kind: &'static str,
    service_name: Option<String>,
    evaluated_at: Option<StoredTime>,
    absent_since: Option<StoredTime>,
    state: &'static str,
    outcome: Option<String>,
    limitations: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MonitorView {
    monitor_id: String,
    name: String,
    state: State,
    #[serde(serialize_with = "serialize_optional_datetime")]
    check_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    evaluated_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    completed_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    last_success_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    fresh_until: Option<DateTime<Utc>>,
    freshness: &'static str,
    limitations: Vec<String>,
    groups: Vec<GroupView>,
    next_group_cursor: Option<String>,
    coverage: Coverage,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryView {
    monitors: Vec<MonitorView>,
    next_cursor: Option<String>,
    #[serde(serialize_with = "crate::time::serialize_datetime")]
    read_at: DateTime<Utc>,
    coverage: Coverage,
}

fn group_view(
    keys: &Keys,
    installation: &str,
    evidence: &Evidence,
    position: i64,
    service: Option<String>,
    value: &Value,
) -> Result<GroupView, ApiError> {
    let Some(key) = value.get("key") else {
        tracing::error!(monitor = %evidence.row.id, "an outcome's group has no key");
        return Err(ApiError::internal());
    };
    let state = if position >= ABSENT_POSITION {
        "absent"
    } else if evidence.state == State::Error {
        "unavailable"
    } else if evidence.freshness == "fresh" {
        "current"
    } else {
        "stale"
    };
    let outcome = value
        .get("outcome")
        .and_then(Value::as_str)
        .filter(|outcome| state == "current" && ROW_OUTCOMES.contains(outcome))
        .map(str::to_owned);
    Ok(GroupView {
        group_id: keys.group_id(installation, &evidence.row, key),
        kind: if key.as_str() == Some("{}") {
            "aggregate"
        } else {
            "group"
        },
        service_name: service,
        evaluated_at: stored_time(value.get("evaluated_at"))?,
        absent_since: stored_time(value.get("absent_since"))?,
        state,
        outcome,
        limitations: if state == "current" {
            known_limitations(value.get("limitations"))
        } else {
            Vec::new()
        },
    })
}

/// Why a read gave no answer.
enum Stop {
    Refused(ApiError),
    TimedOut,
}

impl From<ReadError> for Stop {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::TimedOut => Stop::TimedOut,
            ReadError::Failed(error) => {
                tracing::error!(%error, "a monitor evaluation read failed");
                Stop::Refused(ApiError::internal())
            }
        }
    }
}

impl From<ApiError> for Stop {
    fn from(error: ApiError) -> Self {
        Stop::Refused(error)
    }
}

/// What the three steps of the read found.
struct Found {
    /// One per header read, in order.
    evidence: Vec<Evidence>,
    scan_limited: bool,
    inventory_more: bool,
    /// Indexes into `evidence` of the monitors shown.
    candidates: Vec<usize>,
    payloads: BTreeMap<(String, i64), Value>,
}

struct Plan<'a> {
    services: &'a [String],
    keys: &'a [String],
    monitor_id: Option<&'a str>,
    limit: usize,
    cursor: Option<&'a [Value]>,
    after_monitor: Option<&'a str>,
    after_group: i64,
    now: DateTime<Utc>,
    now_us: i64,
    deadline_us: i64,
    /// The templates the server offers.
    catalog: &'a MonitorCatalog,
}

async fn read(
    session: &mut dyn EvaluationRead,
    plan: &Plan<'_>,
    timing: &EvaluatorTiming,
    signing: &Keys,
) -> Result<Found, Stop> {
    let (rows, scan_limited) = session
        .headers(&HeaderRead {
            read_at: plan.now,
            monitor_id: plan.monitor_id,
            after: plan.after_monitor.filter(|_| plan.services.is_empty()),
            limit: plan.limit,
            service_keys: plan.keys,
        })
        .await?;
    if plan.monitor_id.is_some() && rows.is_empty() {
        return Err(Stop::Refused(ApiError::text(
            StatusCode::NOT_FOUND,
            "Not found",
        )));
    }
    let mut inventory_more =
        plan.monitor_id.is_none() && plan.services.is_empty() && rows.len() > plan.limit;
    let mut headers = rows;
    if inventory_more {
        headers.truncate(plan.limit);
    }
    let mut evidence = headers
        .into_iter()
        .map(|row| Evidence::new(row, plan.services, plan.now, timing, plan.catalog))
        .collect::<Result<Vec<_>, _>>()?;
    if let (Some(_), Some(cursor)) = (plan.monitor_id, plan.cursor) {
        let fingerprint = evidence[0].fingerprint(signing);
        if plan.now_us >= plan.deadline_us || cursor[2].as_str() != Some(fingerprint.as_str()) {
            return Err(Stop::Refused(results_changed()));
        }
    }
    let mut candidates: Vec<usize> = (0..evidence.len()).collect();
    if plan.monitor_id.is_none() && !plan.services.is_empty() {
        candidates.retain(|&i| {
            evidence[i].matched
                && plan
                    .after_monitor
                    .is_none_or(|after| evidence[i].row.id.as_str() > after)
        });
        inventory_more = candidates.len() > plan.limit;
        candidates.truncate(plan.limit);
    }
    let available: Vec<String> = candidates
        .iter()
        .filter(|&&i| evidence[i].available)
        .map(|&i| evidence[i].row.id.clone())
        .collect();
    let scopes = if available.is_empty() {
        BTreeMap::new()
    } else {
        session.scope_positions(&available, plan.keys).await?
    };
    for &i in &candidates {
        let id = evidence[i].row.id.clone();
        evidence[i].populate_positions(scopes.get(&id), plan.services, plan.now_us)?;
    }
    if plan.monitor_id.is_some() && !plan.services.is_empty() {
        candidates.retain(|&i| evidence[i].matched);
    }
    let group_limit = if plan.monitor_id.is_none() {
        PREVIEW_SIZE
    } else {
        plan.limit
    };
    let mut wanted: Vec<(String, i64)> = Vec::new();
    for &i in &candidates {
        let page = evidence[i]
            .positions
            .iter()
            .filter(|(position, _)| *position > plan.after_group)
            .take(group_limit);
        wanted.extend(page.map(|(position, _)| (evidence[i].row.id.clone(), *position)));
    }
    let payloads = if wanted.is_empty() {
        BTreeMap::new()
    } else {
        session.groups_at_positions(&wanted).await?
    };
    Ok(Found {
        evidence,
        scan_limited,
        inventory_more,
        candidates,
        payloads,
    })
}

pub(crate) fn query_latest(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let response = match answer(ctx).await {
            Ok(response) => response,
            Err(error) => axum::response::IntoResponse::into_response(error),
        };
        Ok(private(response))
    })
}

async fn answer(ctx: Ctx) -> Result<axum::response::Response, ApiError> {
    let Some(evaluations) = ctx.app.evaluations() else {
        tracing::error!(
            "the latest-evaluation read is not configured: the server was built without its store"
        );
        return Err(ApiError::internal());
    };
    let caller = format!("key:{}", ctx.caller()?.key_id());
    let query = parse_query(ctx.body.as_ref()).ok_or_else(invalid_query)?;
    let installation = ctx.app.config().installation_id.clone();
    let keys = Keys::new(&ctx.app.signing_secret().secret);
    let now = ctx.app.clock().now();
    // Python's clock reads microseconds.
    let now = DateTime::<Utc>::from_timestamp_micros(now.timestamp_micros()).unwrap_or(now);
    let mut services = query.services.clone().unwrap_or_default();
    services.sort();
    let service_keys: Vec<String> = services.iter().map(|s| service_key(s)).collect();
    let monitor_id = query.monitor_id.as_deref();
    let limit = match query.limit {
        Some(limit) => limit as usize,
        None if monitor_id.is_some() => DEFAULT_GROUP_PAGE,
        None => DEFAULT_INVENTORY_PAGE,
    };
    let scope = |target: Option<&str>, size: usize| {
        py_json(&Value::Array(vec![
            Value::String(installation.clone()),
            Value::String(caller.clone()),
            target.map_or(Value::Null, |t| Value::String(t.to_owned())),
            Value::Array(services.iter().cloned().map(Value::String).collect()),
            Value::from(size as u64),
        ]))
    };
    let cursor = match &query.cursor {
        Some(token) => Some(
            keys.decode_cursor(&scope(monitor_id, limit), token, monitor_id.is_some())
                .ok_or_else(invalid_cursor)?,
        ),
        None => None,
    };
    let now_us = now.timestamp_micros();
    let deadline_us = cursor
        .as_ref()
        .and_then(|c| c[0].as_i64())
        .unwrap_or(now_us + CURSOR_TTL_MICROS);
    if monitor_id.is_none() && now_us >= deadline_us {
        return Err(invalid_cursor());
    }
    let after_monitor = cursor
        .as_ref()
        .filter(|_| monitor_id.is_none())
        .and_then(|c| c[1].as_str());
    let after_group = cursor
        .as_ref()
        .filter(|_| monitor_id.is_some())
        .and_then(|c| c[1].as_i64())
        .unwrap_or(-1);
    let plan = Plan {
        services: &services,
        keys: &service_keys,
        monitor_id,
        limit,
        cursor: cursor.as_deref(),
        after_monitor,
        after_group,
        now,
        now_us,
        deadline_us,
        catalog: ctx.app.monitor_catalog(),
    };
    let selected = !services.is_empty();
    let read_all = async {
        let mut session = evaluations.store.begin().await?;
        read(session.as_mut(), &plan, &evaluations.timing, &keys).await
    };
    let found = match tokio::time::timeout(Duration::from_secs(READ_SECONDS), read_all).await {
        Ok(Ok(found)) => found,
        Ok(Err(Stop::Refused(error))) => return Err(error),
        Ok(Err(Stop::TimedOut)) | Err(_) => {
            let view = QueryView {
                monitors: Vec::new(),
                next_cursor: None,
                read_at: now,
                coverage: Coverage::of(
                    selected,
                    false,
                    Coverage {
                        scan_limited: true,
                        ..Coverage::default()
                    },
                ),
            };
            return Ok(json_response(StatusCode::OK, &view));
        }
    };
    let group_limit = if monitor_id.is_none() {
        PREVIEW_SIZE
    } else {
        limit
    };
    let mut monitors: Vec<MonitorView> = Vec::new();
    let evidence = &found.evidence;
    for &i in &found.candidates {
        let header = &evidence[i];
        let row = &header.row;
        let page: Vec<&(i64, Option<String>)> = header
            .positions
            .iter()
            .filter(|(position, _)| *position > after_group)
            .take(group_limit + 1)
            .collect();
        let mut groups = Vec::new();
        for (position, service) in page.iter().take(group_limit) {
            if let Some(value) = found.payloads.get(&(row.id.clone(), *position)) {
                groups.push(group_view(
                    &keys,
                    &installation,
                    header,
                    *position,
                    service.clone(),
                    value,
                )?);
            }
        }
        let group_cursor = if page.len() > group_limit {
            let group_deadline = if monitor_id.is_none() {
                now_us + CURSOR_TTL_MICROS
            } else {
                deadline_us
            };
            let mut boundaries = vec![group_deadline];
            boundaries.extend(header.expiry_boundaries.iter().copied());
            for boundary in [header.overflow_until, header.fresh_until]
                .into_iter()
                .flatten()
            {
                if boundary > now {
                    boundaries.push(boundary.timestamp_micros());
                }
            }
            let size = if monitor_id.is_none() {
                DEFAULT_GROUP_PAGE
            } else {
                limit
            };
            let payload = Value::Array(vec![
                Value::from(boundaries.iter().copied().min().unwrap_or(group_deadline)),
                Value::from(page[group_limit - 1].0),
                Value::String(header.fingerprint(&keys)),
            ]);
            Some(keys.cursor(&scope(Some(&row.id), size), &payload))
        } else {
            None
        };
        let owns_header = !matches!(
            header.state,
            State::Disabled | State::Unsupported | State::Unevaluated
        );
        let own = |at: Option<DateTime<Utc>>| at.filter(|_| owns_header);
        let aggregate_only = header.positions.len() == 1
            && groups
                .first()
                .is_some_and(|group| group.kind == "aggregate");
        let coverage = Coverage::of(
            selected,
            header.matched,
            Coverage {
                unknown_attribution: header.unknown,
                missing_projection: header.missing,
                evaluation_limited: !header.limitations.is_empty(),
                absence_expired: header.absence_expired,
                absence_overflow: header.overflow_until.is_some_and(|until| until > now),
                aggregate_only,
                more_results: group_cursor.is_some(),
                ..Coverage::default()
            },
        );
        monitors.push(MonitorView {
            monitor_id: row.id.clone(),
            name: row.name.clone(),
            state: header.state,
            check_at: own(row.check_at),
            evaluated_at: own(row.evaluated_at),
            completed_at: own(row.completed_at),
            last_success_at: own(row.last_success_at),
            fresh_until: header.fresh_until,
            freshness: header.freshness,
            limitations: header.limitations.clone(),
            groups,
            next_group_cursor: group_cursor,
            coverage,
        });
    }
    let coverage = Coverage::of(
        selected,
        evidence.iter().any(|h| h.matched),
        Coverage {
            unknown_attribution: evidence.iter().any(|h| h.unknown),
            missing_projection: evidence.iter().any(|h| h.missing),
            evaluation_limited: evidence
                .iter()
                .any(|h| h.relevant && !h.limitations.is_empty()),
            absence_overflow: evidence
                .iter()
                .any(|h| h.relevant && h.overflow_until.is_some_and(|until| until > now)),
            absence_expired: evidence.iter().any(|h| h.absence_expired),
            aggregate_only: !monitors.is_empty()
                && monitors.iter().all(|m| m.coverage.aggregate_only),
            scan_limited: found.scan_limited,
            more_results: found.inventory_more
                || monitors.iter().any(|m| m.next_group_cursor.is_some()),
            ..Coverage::default()
        },
    );
    let next_cursor = match (found.inventory_more, monitors.last()) {
        (true, Some(last)) => Some(keys.cursor(
            &scope(None, limit),
            &Value::Array(vec![
                Value::from(deadline_us),
                Value::String(last.monitor_id.clone()),
            ]),
        )),
        _ => None,
    };
    let view = QueryView {
        monitors,
        next_cursor,
        read_at: now,
        coverage,
    };
    Ok(json_response(StatusCode::OK, &view))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_json_text_escapes_as_ensure_ascii_does() {
        // `bs` stands for a backslash, so the escapes Python writes read as they are here.
        let bs = '\\';
        assert_eq!(
            py_json(&json!([
                "local",
                "key:admin",
                null,
                ["\u{652f}\u{4ed8}", "a\"b\\"],
                10
            ])),
            format!(
                "[\"local\",\"key:admin\",null,[\"{bs}u652f{bs}u4ed8\",\"a{bs}\"b{bs}{bs}\"],10]"
            )
        );
        assert_eq!(
            py_json(&json!("\u{7f}\u{1}\n\u{1f600}")),
            format!("\"{bs}u007f{bs}u0001{bs}n{bs}ud83d{bs}ude00\"")
        );
        assert_eq!(py_json(&json!([355.2, 210.0, true])), "[355.2,210.0,true]");
        assert_eq!(service_key("checkout"), "\"checkout\"");
    }

    #[test]
    fn a_policy_becomes_microseconds_as_timedelta_rounds_it() {
        assert_eq!(seconds_to_micros(355.2), 355_200_000);
        assert_eq!(seconds_to_micros(210.0), 210_000_000);
        assert_eq!(seconds_to_micros(0.000_000_5), 0);
        assert_eq!(seconds_to_micros(0.000_001_5), 2);
    }

    #[test]
    fn the_query_takes_strict_types_and_no_other_fields() {
        let parse = |body: Value| parse_query(Some(&body));
        assert_eq!(
            parse(json!({"services": ["b", "a", "b"], "monitor_id": "m\n", "limit": 21})),
            Some(Query {
                services: Some(vec!["b".into(), "a".into()]),
                monitor_id: Some("m\n".into()),
                cursor: None,
                limit: Some(21),
            })
        );
        for refused in [
            json!({"monitorId": "a", "monitor_id": "b"}),
            json!({"limit": 21}),
            json!({"limit": 5.0}),
            json!({"limit": true}),
            json!({"services": null}),
            json!({"services": []}),
            json!({"services": [""]}),
            json!({"monitorId": "a\u{0}"}),
            json!({"monitorId": "😀".repeat(65)}),
            json!({"cursor": ""}),
            json!({"other": 1}),
            json!([]),
        ] {
            assert_eq!(parse(refused.clone()), None, "{refused}");
        }
        assert!(parse(json!({"monitorId": "😀".repeat(64)})).is_some());
        assert_eq!(parse_query(None), None);
    }

    #[test]
    fn a_cursor_reads_back_only_for_its_scope() {
        let keys = Keys::new(&[7; 32]);
        let token = keys.cursor("scope", &json!([1, "m1"]));
        assert_eq!(
            keys.decode_cursor("scope", &token, false),
            Some(vec![json!(1), json!("m1")])
        );
        assert_eq!(keys.decode_cursor("other", &token, false), None);
        assert_eq!(keys.decode_cursor("scope", &token, true), None);
        // The standard alphabet reads the same.
        let standard: String = token
            .chars()
            .map(|c| match c {
                '-' => '+',
                '_' => '/',
                c => c,
            })
            .collect();
        assert!(keys.decode_cursor("scope", &standard, false).is_some());
        assert_eq!(keys.decode_cursor("scope", "not a cursor", false), None);
    }
}
