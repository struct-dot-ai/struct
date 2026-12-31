//! The Observation routes' requests, checked as the hosted API checks them.
//!
//! Problems are found in the order the hosted API finds them (fields in declaration order, a
//! model's own check only once its fields are valid), and every Observation route answers a 422
//! *input-free*: each problem keeps its `type`, `loc` and `msg`, never the `input` or `ctx`, since
//! a SIL document can be megabytes. See [`input_free`].

use chrono::{DateTime, FixedOffset, Offset, TimeZone, Utc};
use serde_json::{json, Map, Value};

use super::model::{BaselineDependency, ObservationExpiry, Target};
use crate::error::{ApiError, Detail};
use crate::validation::{self as v, Issue, Issues, Loc, Path};

/// The largest `expectedTargetRevision` and `baselineRevision`.
pub const MAX_REVISION: i64 = i64::MAX;
/// The most operations, and dependencies, one draft holds.
pub const MAX_OPERATIONS: usize = 10_000;
/// The most versions one operation lists by definition ID.
pub const MAX_VERSIONS: usize = 4;
pub const MAX_OBSERVATION_ID_LENGTH: usize = 255;

/// An operation as a request gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestOperation {
    AddObservation {
        observation_id: String,
    },
    SetVersions {
        observation_id: String,
        definition_ids: Option<Vec<String>>,
    },
    PrependVersions {
        observation_id: String,
        definition_ids: Option<Vec<String>>,
    },
    RemoveObservation {
        observation_id: String,
    },
    StopObservation {
        observation_id: String,
    },
    RestoreObservation {
        observation_id: String,
    },
    SetDescription {
        observation_id: String,
        description: String,
    },
    SetOverlayExpiry {
        completion: ObservationExpiry,
    },
    EndOverlay,
}

impl RequestOperation {
    pub fn kind(&self) -> &'static str {
        match self {
            RequestOperation::AddObservation { .. } => "addObservation",
            RequestOperation::SetVersions { .. } => "setVersions",
            RequestOperation::PrependVersions { .. } => "prependVersions",
            RequestOperation::RemoveObservation { .. } => "removeObservation",
            RequestOperation::StopObservation { .. } => "stopObservation",
            RequestOperation::RestoreObservation { .. } => "restoreObservation",
            RequestOperation::SetDescription { .. } => "setDescription",
            RequestOperation::SetOverlayExpiry { .. } => "setOverlayExpiry",
            RequestOperation::EndOverlay => "endOverlay",
        }
    }

    pub fn observation_id(&self) -> Option<&str> {
        match self {
            RequestOperation::AddObservation { observation_id }
            | RequestOperation::SetVersions { observation_id, .. }
            | RequestOperation::PrependVersions { observation_id, .. }
            | RequestOperation::RemoveObservation { observation_id }
            | RequestOperation::StopObservation { observation_id }
            | RequestOperation::RestoreObservation { observation_id }
            | RequestOperation::SetDescription { observation_id, .. } => Some(observation_id),
            RequestOperation::SetOverlayExpiry { .. } | RequestOperation::EndOverlay => None,
        }
    }

    pub fn is_lifecycle(&self) -> bool {
        matches!(
            self,
            RequestOperation::SetOverlayExpiry { .. } | RequestOperation::EndOverlay
        )
    }

    /// The definition IDs a `setVersions` or `prependVersions` lists, if it lists them.
    pub fn definition_ids(&self) -> Option<&[String]> {
        match self {
            RequestOperation::SetVersions { definition_ids, .. }
            | RequestOperation::PrependVersions { definition_ids, .. } => definition_ids.as_deref(),
            _ => None,
        }
    }
}

/// `POST /observations/drafts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDraftRequest {
    pub service_name: String,
    pub environment: String,
    pub target: Target,
    pub completion: Option<ObservationExpiry>,
    pub dependencies: Vec<BaselineDependency>,
    pub expected_target_revision: i64,
    pub document: Option<String>,
    pub operations: Vec<RequestOperation>,
}

/// A problem list as the Observation routes answer it: `type`, `loc` and `msg` only. A tag the
/// request chose is not repeated.
pub fn input_free(issues: &[Issue]) -> Value {
    Value::Array(
        issues
            .iter()
            .map(|issue| {
                let msg = if issue.kind == "union_tag_invalid" {
                    match issue
                        .ctx
                        .as_ref()
                        .and_then(|ctx| ctx.get("expected_tags"))
                        .and_then(Value::as_str)
                    {
                        Some(expected) => {
                            format!("The tag doesn't match any of the expected tags: {expected}")
                        }
                        None => "Invalid value.".to_owned(),
                    }
                } else {
                    issue.msg.clone()
                };
                json!({"type": issue.kind, "loc": issue.loc, "msg": msg})
            })
            .collect(),
    )
}

/// An [`ApiError`] whose validation problems are written input-free; any other error unchanged.
pub fn input_free_error(error: ApiError) -> axum::response::Response {
    use axum::response::IntoResponse;
    match &error.detail {
        Detail::Validation(issues) => {
            crate::error::json_response(error.status, &json!({ "detail": input_free(issues) }))
        }
        _ => error.into_response(),
    }
}

// ── Values ──

fn model_type(issues: &mut Issues, at: &Path, value: &Value) {
    issues.push(
        "model_attributes_type",
        at,
        "Input should be a valid dictionary or object to extract fields from",
        value.clone(),
        None,
    );
}

/// An integer as the hosted API reads one in a body: an integer, a boolean, a float without a
/// fraction or text of digits, within the bounds.
pub fn lax_int(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    ge: Option<i64>,
    le: Option<i64>,
) -> Option<i64> {
    let parsed: Option<i128> = match value {
        Value::Bool(flag) => Some(i128::from(*flag)),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Some(i128::from(int))
            } else if let Some(int) = number.as_u64() {
                Some(i128::from(int))
            } else {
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
                if float.abs() >= 1e19 {
                    issues.push(
                        "int_parsing_size",
                        at,
                        "Unable to parse input string as an integer, exceeded maximum size",
                        value.clone(),
                        None,
                    );
                    return None;
                }
                Some(float as i128)
            }
        }
        Value::String(text) => {
            let parsed = int_text(text.trim());
            if parsed.is_none() {
                issues.push(
                    "int_parsing",
                    at,
                    "Input should be a valid integer, unable to parse string as an integer",
                    value.clone(),
                    None,
                );
                return None;
            }
            parsed
        }
        _ => {
            issues.push(
                "int_type",
                at,
                "Input should be a valid integer",
                value.clone(),
                None,
            );
            return None;
        }
    };
    bounded(issues, at, value, parsed?, ge, le)
}

/// Text of an integer as the hosted API parses it: a sign, digits with single underscores between
/// them, and an optional `.0…` fraction.
fn int_text(text: &str) -> Option<i128> {
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let digits = match digits.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() && fraction.bytes().all(|b| b == b'0') => {
            whole
        }
        Some(_) => return None,
        None => digits,
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let number: i128 = digits.replace('_', "").parse().unwrap_or(i128::MAX);
    Some(if negative { -number } else { number })
}

fn bounded(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    number: i128,
    ge: Option<i64>,
    le: Option<i64>,
) -> Option<i64> {
    if let Some(min) = ge.filter(|min| number < i128::from(*min)) {
        issues.push(
            "greater_than_equal",
            at,
            format!("Input should be greater than or equal to {min}"),
            value.clone(),
            Some(json!({ "ge": min })),
        );
        return None;
    }
    if let Some(max) = le.filter(|max| number > i128::from(*max)) {
        issues.push(
            "less_than_equal",
            at,
            format!("Input should be less than or equal to {max}"),
            value.clone(),
            Some(json!({ "le": max })),
        );
        return None;
    }
    i64::try_from(number).ok()
}

/// A strict integer: a JSON integer and nothing else.
pub fn strict_int(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    ge: Option<i64>,
    le: Option<i64>,
) -> Option<i64> {
    let number = match value {
        Value::Number(number) if number.is_i64() || number.is_u64() => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from)),
        _ => None,
    };
    match number {
        Some(number) => bounded(issues, at, value, number, ge, le),
        None => {
            issues.push(
                "int_type",
                at,
                "Input should be a valid integer",
                value.clone(),
                None,
            );
            None
        }
    }
}

/// A name that must be exact: no surrounding spaces and nothing unprintable.
pub fn exact_name(issues: &mut Issues, at: &Path, value: &Value, text: &str) -> bool {
    if v::exact_printable(text) {
        return true;
    }
    issues.value_error(
        at,
        "must have no surrounding spaces or control characters",
        value.clone(),
    );
    false
}

/// A string field with bounds, then the exactness check.
fn exact_text(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    min: usize,
    max: usize,
) -> Option<String> {
    let text = v::string(issues, at, value, Some(min), Some(max))?;
    exact_name(issues, at, value, &text).then_some(text)
}

/// A time with an offset, as the hosted API reads one: ISO 8601 text with a `Z` or `±HH:MM`
/// offset, or Unix seconds. Returns the instant and the text the hosted API writes for it, which
/// keeps the offset given (`+00:00` is written `Z`).
pub fn parse_aware_datetime(text: &str) -> Result<(DateTime<Utc>, String), AwareError> {
    let instant = crate::time::parse_datetime_text(text).map_err(AwareError::Unparsable)?;
    let number = text.parse::<f64>().is_ok();
    let offset = if number {
        Some(0)
    } else {
        offset_seconds(text)
    };
    let Some(offset) = offset else {
        return Err(AwareError::Naive);
    };
    let zone = FixedOffset::east_opt(offset).ok_or(AwareError::Unparsable(
        "unexpected extra characters at the end of the input",
    ))?;
    Ok((instant, pydantic_text(instant, zone)))
}

/// Why text is not a time with an offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwareError {
    Unparsable(&'static str),
    Naive,
}

/// The offset at the end of ISO 8601 text, in seconds east of UTC; `None` when it has none.
fn offset_seconds(text: &str) -> Option<i32> {
    if text.ends_with(['Z', 'z']) {
        return Some(0);
    }
    let time = text.get(11..)?;
    let at = time.rfind(['+', '-'])?;
    let (sign, rest) = time[at..].split_at(1);
    let digits: String = rest.chars().filter(|c| *c != ':').collect();
    let (hours, minutes) = match digits.len() {
        2 => (digits.parse::<i32>().ok()?, 0),
        4 => (
            digits[..2].parse::<i32>().ok()?,
            digits[2..].parse::<i32>().ok()?,
        ),
        _ => return None,
    };
    let seconds = hours * 3600 + minutes * 60;
    Some(if sign == "-" { -seconds } else { seconds })
}

/// A time in its offset, as the hosted API writes it: microseconds only when there are any, and
/// `Z` for a zero offset.
pub fn pydantic_text(instant: DateTime<Utc>, zone: FixedOffset) -> String {
    let local = zone.from_utc_datetime(&instant.naive_utc());
    let micros = instant.timestamp_subsec_micros();
    let mut text = local.format("%Y-%m-%dT%H:%M:%S").to_string();
    if micros != 0 {
        text.push_str(&format!(".{micros:06}"));
    }
    let seconds = zone.fix().local_minus_utc();
    if seconds == 0 {
        text.push('Z');
    } else {
        let sign = if seconds < 0 { '-' } else { '+' };
        let seconds = seconds.abs();
        text.push_str(&format!(
            "{sign}{:02}:{:02}",
            seconds / 3600,
            (seconds % 3600) / 60
        ));
    }
    text
}

/// A time that names its offset, and the text the hosted API writes for it.
fn aware_datetime(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
) -> Option<(DateTime<Utc>, String)> {
    let instant = v::aware_datetime(issues, at, value)?;
    let offset = value.as_str().and_then(offset_seconds).unwrap_or(0);
    let zone = FixedOffset::east_opt(offset).unwrap_or_else(|| Utc.fix());
    Some((instant, pydantic_text(instant, zone)))
}

/// `{"expiresAt", "expiresAfterSeconds"}` with exactly one given.
fn expiry(issues: &mut Issues, at: &Path, value: &Value) -> Option<ObservationExpiry> {
    let Some(object) = value.as_object() else {
        model_type(issues, at, value);
        return None;
    };
    let before = issues.len();
    let expires_at = match v::field(object, "expiresAt", "expires_at") {
        None | Some((_, Value::Null)) => None,
        Some((key, value)) => aware_datetime(issues, &at.key(key), value),
    };
    let expires_after_seconds =
        match v::field(object, "expiresAfterSeconds", "expires_after_seconds") {
            None | Some((_, Value::Null)) => None,
            Some((key, value)) => strict_int(
                issues,
                &at.key(key),
                value,
                Some(1),
                Some(i64::from(i32::MAX)),
            ),
        };
    if issues.len() != before {
        return None;
    }
    if expires_at.is_none() == expires_after_seconds.is_none() {
        issues.value_error(
            at,
            "give exactly one of expiresAt and expiresAfterSeconds",
            value.clone(),
        );
        return None;
    }
    Some(ObservationExpiry {
        expires_at,
        expires_after_seconds,
    })
}

/// A discriminated union member: the object and its tag, or the problem the hosted API reports.
fn tagged<'a>(
    issues: &mut Issues,
    at: &Path,
    value: &'a Value,
    tags: &[&str],
) -> Option<(&'a str, &'a Map<String, Value>)> {
    let Some(object) = value.as_object() else {
        model_type(issues, at, value);
        return None;
    };
    let Some(tag) = object.get("kind") else {
        issues.push(
            "union_tag_not_found",
            at,
            "Unable to extract tag using discriminator 'kind'",
            value.clone(),
            Some(json!({ "discriminator": "'kind'" })),
        );
        return None;
    };
    let expected = tags
        .iter()
        .map(|tag| format!("'{tag}'"))
        .collect::<Vec<_>>()
        .join(", ");
    match tag.as_str().filter(|tag| tags.contains(tag)) {
        Some(tag) => Some((tag, object)),
        None => {
            let shown = match tag {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            issues.push(
                "union_tag_invalid",
                at,
                format!(
                    "Input tag '{shown}' found using 'kind' does not match any of the expected tags: {expected}"
                ),
                value.clone(),
                Some(json!({ "discriminator": "'kind'", "tag": shown, "expected_tags": expected })),
            );
            None
        }
    }
}

fn required<'a>(
    issues: &mut Issues,
    at: &Path,
    object: &'a Map<String, Value>,
    alias: &str,
    name: &str,
) -> Option<(Path, &'a Value)> {
    match v::field(object, alias, name) {
        Some((key, value)) => Some((at.key(key), value)),
        None => {
            // Observation routes never repeat the input, so none is kept.
            issues.missing(&at.key(alias), Value::Null);
            None
        }
    }
}

fn observation_id(issues: &mut Issues, at: &Path, object: &Map<String, Value>) -> Option<String> {
    let (here, value) = required(issues, at, object, "observationId", "observation_id")?;
    exact_text(issues, &here, value, 1, MAX_OBSERVATION_ID_LENGTH)
}

/// A definition ID as a request names one: `^[A-Za-z0-9_.:-]{1,64}$`.
pub fn is_definition_id(text: &str) -> bool {
    (1..=64).contains(&text.chars().count())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn definition_ids(
    issues: &mut Issues,
    at: &Path,
    object: &Map<String, Value>,
) -> Option<Option<Vec<String>>> {
    match v::field(object, "definitionIds", "definition_ids") {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => {
            let here = at.key(key);
            let items = v::list(issues, &here, value, Some(MAX_VERSIONS))?;
            let before = issues.len();
            let mut ids = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let place = here.index(index);
                match item {
                    Value::String(text) if is_definition_id(text) => ids.push(text.clone()),
                    Value::String(_) => issues.push(
                        "string_pattern_mismatch",
                        &place,
                        "String should match pattern '^[A-Za-z0-9_.:-]{1,64}$'",
                        item.clone(),
                        Some(json!({ "pattern": "^[A-Za-z0-9_.:-]{1,64}$" })),
                    ),
                    other => issues.push(
                        "string_type",
                        &place,
                        "Input should be a valid string",
                        other.clone(),
                        None,
                    ),
                }
            }
            (issues.len() == before).then_some(Some(ids))
        }
    }
}

const OPERATION_TAGS: [&str; 9] = [
    "addObservation",
    "setVersions",
    "prependVersions",
    "removeObservation",
    "stopObservation",
    "restoreObservation",
    "setDescription",
    "setOverlayExpiry",
    "endOverlay",
];

fn operation(issues: &mut Issues, at: &Path, value: &Value) -> Option<RequestOperation> {
    let (tag, object) = tagged(issues, at, value, &OPERATION_TAGS)?;
    let here = at.key(tag);
    let before = issues.len();
    let operation = match tag {
        "setOverlayExpiry" => {
            let (place, value) = required(issues, &here, object, "completion", "completion")?;
            RequestOperation::SetOverlayExpiry {
                completion: expiry(issues, &place, value)?,
            }
        }
        "endOverlay" => RequestOperation::EndOverlay,
        _ => {
            let id = observation_id(issues, &here, object);
            match tag {
                "setVersions" | "prependVersions" => {
                    let ids = definition_ids(issues, &here, object);
                    let (id, ids) = (id?, ids?);
                    if tag == "setVersions" {
                        RequestOperation::SetVersions {
                            observation_id: id,
                            definition_ids: ids,
                        }
                    } else {
                        RequestOperation::PrependVersions {
                            observation_id: id,
                            definition_ids: ids,
                        }
                    }
                }
                "setDescription" => {
                    let description = required(issues, &here, object, "description", "description")
                        .and_then(|(place, value)| v::string(issues, &place, value, Some(1), None));
                    RequestOperation::SetDescription {
                        observation_id: id?,
                        description: description?,
                    }
                }
                "addObservation" => RequestOperation::AddObservation {
                    observation_id: id?,
                },
                "removeObservation" => RequestOperation::RemoveObservation {
                    observation_id: id?,
                },
                "stopObservation" => RequestOperation::StopObservation {
                    observation_id: id?,
                },
                _ => RequestOperation::RestoreObservation {
                    observation_id: id?,
                },
            }
        }
    };
    (issues.len() == before).then_some(operation)
}

fn target(issues: &mut Issues, at: &Path, value: &Value) -> Option<Target> {
    let (tag, object) = tagged(issues, at, value, &["baseline", "overlay"])?;
    if tag == "baseline" {
        return Some(Target::Baseline);
    }
    let here = at.key(tag);
    let (place, id) = required(issues, &here, object, "id", "id")?;
    exact_text(issues, &place, id, 1, 255).map(Target::Overlay)
}

fn dependency(issues: &mut Issues, at: &Path, value: &Value) -> Option<BaselineDependency> {
    let Some(object) = value.as_object() else {
        model_type(issues, at, value);
        return None;
    };
    let id = observation_id(issues, at, object);
    let revision = required(issues, at, object, "baselineRevision", "baseline_revision")
        .and_then(|(place, value)| strict_int(issues, &place, value, Some(1), Some(MAX_REVISION)));
    Some(BaselineDependency {
        observation_id: id?,
        baseline_revision: revision?,
    })
}

/// The body every Observation route that takes one must have: an object.
pub fn body_object(body: Option<&Value>) -> Result<&Map<String, Value>, ApiError> {
    let root = Path::body();
    let mut issues = Issues::new();
    match body {
        None => {
            issues.missing(&root, Value::Null);
            Err(ApiError::validation(issues.into_vec()))
        }
        Some(Value::Object(object)) => Ok(object),
        Some(other) => {
            model_type(&mut issues, &root, other);
            Err(ApiError::validation(issues.into_vec()))
        }
    }
}

/// The body of `POST /observations/drafts`.
pub fn create_draft(body: Option<&Value>) -> Result<CreateDraftRequest, ApiError> {
    let object = body_object(body)?;
    let root = Path::body();
    let mut issues = Issues::new();
    let text_field = |issues: &mut Issues, alias: &str, name: &str| {
        required(issues, &root, object, alias, name)
            .and_then(|(place, value)| exact_text(issues, &place, value, 1, 255))
    };
    let service_name = text_field(&mut issues, "serviceName", "service_name");
    let environment = text_field(&mut issues, "environment", "environment");
    let target = required(&mut issues, &root, object, "target", "target")
        .and_then(|(place, value)| target(&mut issues, &place, value));
    let completion = match v::field(object, "completion", "completion") {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => expiry(&mut issues, &root.key(key), value).map(Some),
    };
    let dependencies = match v::field(object, "dependencies", "dependencies") {
        None => Some(Vec::new()),
        Some((key, value)) => {
            let here = root.key(key);
            v::list(&mut issues, &here, value, Some(MAX_OPERATIONS)).and_then(|items| {
                let before = issues.len();
                let mut found = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    if issues.is_full() {
                        break;
                    }
                    found.extend(dependency(&mut issues, &here.index(index), item));
                }
                (issues.len() == before).then_some(found)
            })
        }
    };
    let expected = required(
        &mut issues,
        &root,
        object,
        "expectedTargetRevision",
        "expected_target_revision",
    )
    .and_then(|(place, value)| lax_int(&mut issues, &place, value, Some(0), Some(MAX_REVISION)));
    let document = match v::field(object, "document", "document") {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => {
            v::string(&mut issues, &root.key(key), value, Some(1), None).map(Some)
        }
    };
    let operations = required(&mut issues, &root, object, "operations", "operations").and_then(
        |(place, value)| {
            let items = v::list(&mut issues, &place, value, Some(MAX_OPERATIONS))?;
            let before = issues.len();
            let mut found = Vec::new();
            for (index, item) in items.iter().enumerate() {
                if issues.is_full() {
                    break;
                }
                found.extend(operation(&mut issues, &place.index(index), item));
            }
            if issues.len() != before {
                return None;
            }
            v::list_min_length(&mut issues, &place, value, found.len(), 1).then_some(found)
        },
    );
    issues.finish()?;
    match (
        service_name,
        environment,
        target,
        completion,
        dependencies,
        expected,
        document,
        operations,
    ) {
        (
            Some(service_name),
            Some(environment),
            Some(target),
            Some(completion),
            Some(dependencies),
            Some(expected_target_revision),
            Some(document),
            Some(operations),
        ) => Ok(CreateDraftRequest {
            service_name,
            environment,
            target,
            completion,
            dependencies,
            expected_target_revision,
            document,
            operations,
        }),
        _ => Err(ApiError::internal()),
    }
}

/// The body of `PUT /observations/scopes/{scope_id}/archive`: the scope as the caller saw it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveScopeRequest {
    pub expected_head_revision: i64,
    pub expected_archive_version: i64,
}

/// Its problems go after the path's, as the hosted API lists them. A number past what a scope can
/// hold is valid there and matches no scope, so it reads as the largest one.
pub fn archive_scope(issues: &mut Issues, body: Option<&Value>) -> ArchiveScopeRequest {
    let root = Path::body();
    let object = match body {
        Some(Value::Object(object)) => object,
        Some(other) => {
            model_type(issues, &root, other);
            return ArchiveScopeRequest::default();
        }
        None => {
            issues.missing(&root, Value::Null);
            return ArchiveScopeRequest::default();
        }
    };
    let mut number = |alias: &str, name: &str| {
        required(issues, &root, object, alias, name)
            .and_then(|(place, value)| lax_int(issues, &place, value, Some(0), None))
            .unwrap_or(i64::MAX)
    };
    ArchiveScopeRequest {
        expected_head_revision: number("expectedHeadRevision", "expected_head_revision"),
        expected_archive_version: number("expectedArchiveVersion", "expected_archive_version"),
    }
}

/// The body of `POST /observations/validate`: `{"document": <text>}`.
pub fn validate_document(body: Option<&Value>) -> Result<String, ApiError> {
    let object = body_object(body)?;
    let mut issues = Issues::new();
    let document = required(&mut issues, &Path::body(), object, "document", "document")
        .and_then(|(place, value)| v::string(&mut issues, &place, value, Some(1), None));
    issues.finish()?;
    document.ok_or_else(ApiError::internal)
}

/// A path parameter that names a draft, scope, preview or artifact: `^[A-Za-z0-9_-]{1,64}$`.
/// A value that does not fit adds its problem to `issues`, so path and query problems are
/// reported together, in the hosted API's order.
pub fn id_parameter(issues: &mut Issues, name: &str, value: &str) {
    let fits = (1..=64).contains(&value.chars().count())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !fits {
        issues.push(
            "string_pattern_mismatch",
            &Path::path_parameter(name),
            "String should match pattern '^[A-Za-z0-9_-]{1,64}$'",
            Value::String(value.to_owned()),
            Some(json!({ "pattern": "^[A-Za-z0-9_-]{1,64}$" })),
        );
    }
}

/// Where a list of problems starts, for tests.
pub fn loc_of(issue: &Issue) -> Vec<String> {
    issue
        .loc
        .iter()
        .map(|part| match part {
            Loc::Key(key) => key.clone(),
            Loc::Index(index) => index.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problems(body: Value) -> Value {
        match create_draft(Some(&body)) {
            Ok(_) => Value::Null,
            Err(error) => match error.detail {
                Detail::Validation(issues) => input_free(&issues),
                other => panic!("{other:?}"),
            },
        }
    }

    fn base() -> Value {
        json!({"serviceName": "a", "environment": "e", "target": {"kind": "baseline"},
               "expectedTargetRevision": 0, "operations": [{"kind": "addObservation", "observationId": "x"}]})
    }

    fn with(key: &str, value: Value) -> Value {
        let mut body = base();
        body[key] = value;
        body
    }

    #[test]
    fn reports_what_the_hosted_api_reports_in_its_order() {
        assert_eq!(
            problems(json!({})),
            json!([
                {"type": "missing", "loc": ["body", "serviceName"], "msg": "Field required"},
                {"type": "missing", "loc": ["body", "environment"], "msg": "Field required"},
                {"type": "missing", "loc": ["body", "target"], "msg": "Field required"},
                {"type": "missing", "loc": ["body", "expectedTargetRevision"], "msg": "Field required"},
                {"type": "missing", "loc": ["body", "operations"], "msg": "Field required"}])
        );
        assert_eq!(
            problems(with("target", json!({"kind": "nope"}))),
            json!([{"type": "union_tag_invalid", "loc": ["body", "target"],
                    "msg": "The tag doesn't match any of the expected tags: 'baseline', 'overlay'"}])
        );
        assert_eq!(
            problems(with("target", json!({"kind": "overlay", "id": " x"}))),
            json!([{"type": "value_error", "loc": ["body", "target", "overlay", "id"],
                    "msg": "Value error, must have no surrounding spaces or control characters"}])
        );
        assert_eq!(
            problems(with("operations", json!([]))),
            json!([{"type": "too_short", "loc": ["body", "operations"],
                    "msg": "List should have at least 1 item after validation, not 0"}])
        );
        assert_eq!(
            problems(with(
                "operations",
                json!([{"kind": "nope"}, {"observationId": "x"}, "s",
                {"kind": "setVersions", "observationId": "x", "definitionIds": ["bad id!"]},
                {"kind": "setDescription", "observationId": "x", "description": ""}])
            )),
            json!([
                {"type": "union_tag_invalid", "loc": ["body", "operations", 0], "msg": "The tag doesn't match any of the expected tags: 'addObservation', 'setVersions', 'prependVersions', 'removeObservation', 'stopObservation', 'restoreObservation', 'setDescription', 'setOverlayExpiry', 'endOverlay'"},
                {"type": "union_tag_not_found", "loc": ["body", "operations", 1], "msg": "Unable to extract tag using discriminator 'kind'"},
                {"type": "model_attributes_type", "loc": ["body", "operations", 2], "msg": "Input should be a valid dictionary or object to extract fields from"},
                {"type": "string_pattern_mismatch", "loc": ["body", "operations", 3, "setVersions", "definitionIds", 0], "msg": "String should match pattern '^[A-Za-z0-9_.:-]{1,64}$'"},
                {"type": "string_too_short", "loc": ["body", "operations", 4, "setDescription", "description"], "msg": "String should have at least 1 character"}])
        );
        assert_eq!(
            problems(with(
                "completion",
                json!({"expiresAt": "2030-01-01T00:00:00"})
            )),
            json!([{"type": "timezone_aware", "loc": ["body", "completion", "expiresAt"], "msg": "Input should have timezone info"}])
        );
        assert_eq!(
            problems(with("completion", json!({}))),
            json!([{"type": "value_error", "loc": ["body", "completion"], "msg": "Value error, give exactly one of expiresAt and expiresAfterSeconds"}])
        );
        assert_eq!(
            problems(with(
                "dependencies",
                json!([{"observationId": "x", "baselineRevision": 0}, {"baselineRevision": "1"}])
            )),
            json!([
                {"type": "greater_than_equal", "loc": ["body", "dependencies", 0, "baselineRevision"], "msg": "Input should be greater than or equal to 1"},
                {"type": "missing", "loc": ["body", "dependencies", 1, "observationId"], "msg": "Field required"},
                {"type": "int_type", "loc": ["body", "dependencies", 1, "baselineRevision"], "msg": "Input should be a valid integer"}])
        );
    }

    #[test]
    fn an_expiry_outside_the_years_1_to_9999_is_refused_as_the_hosted_api_refuses_it() {
        let year_0 = "Input should be a valid datetime, year 0 is out of range";
        let after =
            "Input should be a valid datetime, dates after 9999 are not supported as unix timestamps";
        let naive = "Input should have timezone info";
        for (value, kind, msg) in [
            (json!("0000-01-01T00:00:00Z"), "datetime_parsing", year_0),
            (json!(-62_135_596_801_000_i64), "datetime_parsing", year_0),
            (json!(1_766_200_000_000_000_i64), "datetime_parsing", after),
            (json!("0000-01-01"), "timezone_aware", naive),
        ] {
            let completion = json!({"expiresAt": value});
            assert_eq!(
                problems(with("completion", completion.clone())),
                json!([{"type": kind, "loc": ["body", "completion", "expiresAt"], "msg": msg}])
            );
            assert_eq!(
                problems(with(
                    "operations",
                    json!([{"kind": "setOverlayExpiry", "completion": completion}])
                )),
                json!([{"type": kind, "msg": msg, "loc":
                    ["body", "operations", 0, "setOverlayExpiry", "completion", "expiresAt"]}])
            );
        }
    }

    #[test]
    fn an_expiry_keeps_its_instant_and_the_offset_it_was_written_in() {
        for (value, written) in [
            (
                json!("0001-01-01T00:30:00+01:00"),
                "0001-01-01T00:30:00+01:00",
            ),
            (
                json!("9999-12-31T23:30:00-01:00"),
                "9999-12-31T23:30:00-01:00",
            ),
            (
                json!(253_402_300_799_999_i64),
                "9999-12-31T23:59:59.999000Z",
            ),
            (json!("1830000000"), "2027-12-28T13:20:00Z"),
            (json!(1_830_000_000_000.5), "2027-12-28T13:20:00.000500Z"),
        ] {
            let body = with("completion", json!({"expiresAt": value}));
            let draft = create_draft(Some(&body)).unwrap();
            let (instant, text) = draft.completion.unwrap().expires_at.unwrap();
            assert_eq!(text, written);
            assert_eq!(parse_aware_datetime(written), Ok((instant, text)));
        }
    }

    #[test]
    fn reads_integers_and_times_as_the_hosted_api_does() {
        for value in [
            json!("5"),
            json!(5.0),
            json!(" 5 "),
            json!("1_0"),
            json!(true),
        ] {
            assert!(
                problems(with("expectedTargetRevision", value.clone())).is_null(),
                "{value}"
            );
        }
        assert_eq!(
            problems(with("expectedTargetRevision", json!(5.5)))[0]["type"],
            "int_from_float"
        );
        assert_eq!(
            problems(with("expectedTargetRevision", json!("x")))[0]["type"],
            "int_parsing"
        );
        let text = |input: &str| parse_aware_datetime(input).map(|(_, text)| text);
        assert_eq!(
            text("2026-12-04T10:00:00+02:00").as_deref(),
            Ok("2026-12-04T10:00:00+02:00")
        );
        assert_eq!(
            text("2026-12-04T10:00:00.5+00:00").as_deref(),
            Ok("2026-12-04T10:00:00.500000Z")
        );
        assert_eq!(
            text("2026-12-04 10:00Z").as_deref(),
            Ok("2026-12-04T10:00:00Z")
        );
        assert_eq!(
            text("2026-12-04T10:00:00+0100").as_deref(),
            Ok("2026-12-04T10:00:00+01:00")
        );
        assert_eq!(
            text("2026-12-04T10:00:00.123456789-05:30").as_deref(),
            Ok("2026-12-04T10:00:00.123456-05:30")
        );
        assert_eq!(text("2026-12-04"), Err(AwareError::Naive));
    }
}
