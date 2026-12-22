//! The bodies and queries of the monitor routes, read as the hosted API reads them: each field's
//! type and bounds in the order its request model declares them, then, once every field is valid,
//! the model's own checks in their order, with the same error types, places and words.
//!
//! A nested config the model checks inside one of its own checks (a template's `sourceConfig`, a
//! delivery config's `config`) reports its problems at the body's top level, under `body` and the
//! config's own field name, as the hosted API does.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use super::monitors_fields::{dict, int_bounds, lax_bool, lax_float, lax_int, literal};
use super::monitors_receivers::{check_webhook_url_written, py_strip};
use crate::error::ApiError;
use crate::receivers::{Place, Receivers};
use crate::store::monitoring::Network;
use crate::validation::{self as v, Issues, Path};

const SEVERITIES: [&str; 3] = ["info", "warning", "critical"];
const SOURCE_TYPES: [&str; 2] = ["template", "condition"];
const COMPARATORS: [&str; 6] = ["gt", "lt", "gte", "lte", "eq", "neq"];
const NO_DATA_BEHAVIORS: [&str; 3] = ["ignore", "resolve", "alert"];
/// The cadence ladder, and the two cadences only condition monitors take.
pub(crate) const LADDER: [i64; 4] = [60, 300, 900, 3600];
pub(crate) const CONDITION_ONLY_CADENCES: [i64; 2] = [7200, 21600];
pub(crate) const MAX_RECOVERY_FOR_SECONDS: i64 = 86_400;
pub(crate) const MIN_GROUP_EXPIRY_SECONDS: i64 = 3_600;
pub(crate) const MAX_GROUP_EXPIRY_SECONDS: i64 = 259_200;
pub(crate) const DEFAULT_GROUP_EXPIRY_SECONDS: i64 = 86_400;
pub(crate) const DEFAULT_NO_DATA_THRESHOLD_SECONDS: i64 = 600;
/// The largest no-data threshold: its column holds 32 bits. The hosted API sets no upper bound, so
/// a larger value is refused here before a save rather than stored as another number.
pub(crate) const MAX_NO_DATA_THRESHOLD_SECONDS: i64 = i32::MAX as i64;
pub(crate) const MAX_MONITOR_NOTIFICATION_GROUPS: usize = 10;
pub(crate) const MAX_DELIVERY_CONFIGS: usize = 20;

/// `(60, 300, 900, 3600)`, as Python prints a tuple.
fn tuple(values: &[i64]) -> String {
    let items: Vec<String> = values.iter().map(i64::to_string).collect();
    format!("({})", items.join(", "))
}

/// A threshold as stored and shown: `{"comparator", "value"}`, the value a float.
pub(crate) fn threshold_json(comparator: &str, value: f64) -> Value {
    json!({ "comparator": comparator, "value": value })
}

/// `POST /monitors/`'s body.
#[derive(Debug, Clone)]
pub(crate) struct CreateMonitor {
    pub name: String,
    pub description: Option<String>,
    pub severity: String,
    pub source_type: String,
    /// With a template's id under `template_id`.
    pub source_config: Value,
    pub evaluation_window_seconds: Option<i64>,
    pub cadence_seconds: Option<i64>,
    pub threshold: Option<Value>,
    pub for_seconds: i64,
    pub recovery_for_seconds: i64,
    pub enabled: bool,
    pub labels: Value,
    pub group_by_keys: Vec<String>,
    /// As sent.
    pub delivery_configs: Vec<Value>,
    pub notification_group_ids: Vec<String>,
    pub no_data_behavior: Option<String>,
    pub no_data_threshold_seconds: i64,
    pub group_expiry_seconds: i64,
}

/// `POST /monitors/preview`'s body (`MonitorPreviewRequest`).
#[derive(Debug, Clone)]
pub(crate) struct PreviewMonitor {
    pub source_type: String,
    pub source_config: Value,
    /// The monitor's name, which the card preview's heading and suggestion read.
    pub name: Option<String>,
    /// `info`, `warning` or `critical`: the level the card preview is drawn at.
    pub severity: Option<String>,
    pub threshold: Option<Value>,
    pub cadence_seconds: Option<i64>,
    pub evaluation_window_seconds: Option<i64>,
    pub for_seconds: i64,
    pub group_by_keys: Vec<String>,
}

/// `PUT /monitors/{monitor_id}`'s body: every field optional; an absent or null one is left as it
/// is.
#[derive(Debug, Clone, Default)]
pub(crate) struct UpdateMonitor {
    pub name: Option<String>,
    pub description: Option<String>,
    pub severity: Option<String>,
    pub source_type: Option<String>,
    pub source_config: Option<Value>,
    pub evaluation_window_seconds: Option<i64>,
    pub cadence_seconds: Option<i64>,
    pub threshold: Option<Value>,
    pub for_seconds: Option<i64>,
    pub recovery_for_seconds: Option<i64>,
    pub enabled: Option<bool>,
    pub labels: Option<Value>,
    pub group_by_keys: Option<Vec<String>>,
    pub delivery_configs: Option<Vec<Value>>,
    pub notification_group_ids: Option<Vec<String>>,
    pub no_data_behavior: Option<String>,
    pub no_data_threshold_seconds: Option<i64>,
    pub group_expiry_seconds: Option<i64>,
    /// Refuse the change when the monitor's `updated_at` is not this one.
    pub expected_updated_at: Option<DateTime<Utc>>,
}

/// `POST /monitors/presets/expand`'s body.
#[derive(Debug, Clone)]
pub(crate) struct ExpandPreset {
    pub preset_id: String,
    pub params: Value,
    pub comparator: String,
    pub value: f64,
    pub evaluation_window_seconds: i64,
    pub cadence_seconds: i64,
    pub group_by_keys: Vec<String>,
}

/// `POST /monitors/{monitor_id}/silence`'s body.
#[derive(Debug, Clone)]
pub(crate) struct Silence {
    pub silenced_until: DateTime<Utc>,
    pub reason: Option<String>,
}

/// The body of `POST /monitors/{monitor_id}/firings/{firing_id}/resolve` and `.../redispatch`. A
/// re-dispatch reads the reason and, as the hosted API, keeps nothing of it.
#[derive(Debug, Clone)]
pub(crate) struct FiringAction {
    pub reason: Option<String>,
}

// ── Fields ──

/// A field of `object` by its camelCase or snake_case name: `None` when absent, else where it was
/// found and its value.
fn field<'a>(
    object: &'a Map<String, Value>,
    root: &Path,
    alias: &str,
    name: &str,
) -> Option<(Path, &'a Value)> {
    v::field(object, alias, name).map(|(key, value)| (root.key(key), value))
}

/// An optional field: absent or null is `Some(None)`; `None` when its value was refused.
fn optional<'a, T>(
    object: &'a Map<String, Value>,
    root: &Path,
    alias: &str,
    name: &str,
    read: impl FnOnce(&Path, &'a Value) -> Option<T>,
) -> Option<Option<T>> {
    match field(object, root, alias, name) {
        None | Some((_, Value::Null)) => Some(None),
        Some((here, value)) => read(&here, value).map(Some),
    }
}

/// A field with a default: absent is the default (a null is read, and refused by most types).
fn defaulted<'a, T>(
    object: &'a Map<String, Value>,
    root: &Path,
    alias: &str,
    name: &str,
    default: T,
    read: impl FnOnce(&Path, &'a Value) -> Option<T>,
) -> Option<T> {
    match field(object, root, alias, name) {
        None => Some(default),
        Some((here, value)) => read(&here, value),
    }
}

fn int_field(
    issues: &mut Issues,
    here: &Path,
    value: &Value,
    ge: Option<i64>,
    le: Option<i64>,
) -> Option<i64> {
    let number = lax_int(issues, here, value)?;
    int_bounds(issues, here, value, number, ge, le)
}

/// `_validate_evaluation_window`.
fn window_field(issues: &mut Issues, here: &Path, value: &Value) -> Option<i64> {
    let window = lax_int(issues, here, value)?;
    if window < 60 {
        issues.value_error(here, "evaluationWindowSeconds must be >= 60", value.clone());
        return None;
    }
    if window > 30 * 86_400 {
        issues.value_error(
            here,
            "evaluationWindowSeconds must be <= 30 days",
            value.clone(),
        );
        return None;
    }
    Some(window)
}

/// `_validate_cadence`: any monitor cadence.
fn cadence_field(issues: &mut Issues, here: &Path, value: &Value) -> Option<i64> {
    let cadence = lax_int(issues, here, value)?;
    if !LADDER.contains(&cadence) && !CONDITION_ONLY_CADENCES.contains(&cadence) {
        issues.value_error(
            here,
            &format!(
                "cadenceSeconds must be one of {}, or {} for a condition monitor (got {cadence})",
                tuple(&LADDER),
                tuple(&CONDITION_ONLY_CADENCES)
            ),
            value.clone(),
        );
        return None;
    }
    Some(cadence)
}

/// `MonitorThreshold`: a comparator and a value.
fn threshold_field(issues: &mut Issues, here: &Path, value: &Value) -> Option<Value> {
    let (comparator, number) = threshold_parts(issues, here, value)?;
    if number.is_finite() {
        return Some(threshold_json(&comparator, number));
    }
    // JSON has no NaN or infinity: such a value stays as Python's `repr` of it, which the
    // template's expansion reads back as the float it is and refuses as the hosted API does.
    let text = if number.is_nan() {
        "nan"
    } else if number > 0.0 {
        "inf"
    } else {
        "-inf"
    };
    Some(json!({ "comparator": comparator, "value": text }))
}

/// A `MonitorThreshold`'s comparator and value, the value a float that may be NaN or infinite
/// (`"NaN"`, `"inf"`, or a number past a float's range), as Pydantic reads it.
fn threshold_parts(issues: &mut Issues, here: &Path, value: &Value) -> Option<(String, f64)> {
    v::object(issues, here, value)?;
    let comparator = v::required(issues, here, value, "comparator", "comparator")
        .and_then(|(at, value)| literal(issues, &at, value, &COMPARATORS));
    let number = v::required(issues, here, value, "value", "value")
        .and_then(|(at, value)| lax_float(issues, &at, value));
    Some((comparator?, number?))
}

/// A `Dict[str, str]` of labels, then `validate_monitor_labels`.
fn labels_field(issues: &mut Issues, here: &Path, value: &Value) -> Option<Value> {
    let object = dict(issues, here, value)?;
    let before = issues.len();
    for (key, item) in object {
        if !item.is_string() {
            issues.push(
                "string_type",
                &here.key(key),
                "Input should be a valid string",
                item.clone(),
                None,
            );
        }
    }
    if issues.len() != before {
        return None;
    }
    match super::monitors_condition::validate_monitor_labels(value) {
        Ok(()) => Some(value.clone()),
        Err(message) => {
            issues.value_error(here, &message, value.clone());
            None
        }
    }
}

/// A `List[str]`, with an upper length limit when given.
fn strings_field(
    issues: &mut Issues,
    here: &Path,
    value: &Value,
    max: Option<usize>,
) -> Option<Vec<String>> {
    let items = v::list(issues, here, value, max)?;
    let before = issues.len();
    let mut strings = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match item {
            Value::String(text) => strings.push(text.clone()),
            other => issues.push(
                "string_type",
                &here.index(index),
                "Input should be a valid string",
                other.clone(),
                None,
            ),
        }
    }
    (issues.len() == before).then_some(strings)
}

/// A `List[str]` of group keys, then `validate_group_by_keys`.
fn group_keys_field(issues: &mut Issues, here: &Path, value: &Value) -> Option<Vec<String>> {
    strings_field(issues, here, value, None)?;
    match super::monitors_condition::validate_group_by_keys(value) {
        Ok(keys) => Some(keys),
        Err(message) => {
            issues.value_error(here, &message, value.clone());
            None
        }
    }
}

/// A `List[Dict[str, Any]]` of delivery configs, at most 20.
fn configs_field(issues: &mut Issues, here: &Path, value: &Value) -> Option<Vec<Value>> {
    let items = v::list(issues, here, value, Some(MAX_DELIVERY_CONFIGS))?;
    let before = issues.len();
    for (index, item) in items.iter().enumerate() {
        dict(issues, &here.index(index), item);
    }
    (issues.len() == before).then(|| items.clone())
}

/// `source_config`'s field check: a dict, with a template's id moved to `template_id`.
fn source_config_field(issues: &mut Issues, here: &Path, value: &Value) -> Option<Value> {
    dict(issues, here, value)?;
    Some(super::monitors_condition::canonical_source_config(value))
}

// ── The models' own checks ──

/// Where a nested model's problem is reported: at the body's top level, under the nested model's
/// own field name, as the hosted API reports a validation error raised inside one of its checks.
fn top(key: &str) -> Path {
    Path::body().key(key)
}

/// `TemplateSourceConfig.model_validate(source_config)`: a `template_id` string and `params`
/// mapping. Problems are reported under `body`.
fn check_template_source(issues: &mut Issues, source_config: &Value) -> bool {
    let before = issues.len();
    let object = source_config.as_object().cloned().unwrap_or_default();
    match v::field(&object, "templateId", "template_id") {
        None => issues.missing(&top("templateId"), source_config.clone()),
        Some((_, Value::String(_))) => {}
        Some((key, other)) => {
            issues.push(
                "string_type",
                &top(key),
                "Input should be a valid string",
                other.clone(),
                None,
            );
        }
    }
    if let Some(params) = object.get("params") {
        dict(issues, &top("params"), params);
    }
    issues.len() == before
}

/// `_validate_source_fields` for a template monitor: the ladder, then the fields it requires.
fn check_template_fields(
    issues: &mut Issues,
    body: &Value,
    source_type: &str,
    threshold: bool,
    window: bool,
    cadence: Option<i64>,
) -> bool {
    if source_type == "condition" {
        return true;
    }
    if let Some(cadence) = cadence.filter(|c| !LADDER.contains(c)) {
        issues.value_error(
            &Path::body(),
            &format!(
                "cadenceSeconds must be one of {} for {source_type} monitors (got {cadence}); {} are \
                 for condition monitors",
                tuple(&LADDER),
                tuple(&CONDITION_ONLY_CADENCES)
            ),
            body.clone(),
        );
        return false;
    }
    let missing: Vec<&str> = [
        ("threshold", threshold),
        ("evaluationWindowSeconds", window),
        ("cadenceSeconds", cadence.is_some()),
    ]
    .iter()
    .filter(|(_, present)| !present)
    .map(|(name, _)| *name)
    .collect();
    if !missing.is_empty() {
        issues.value_error(
            &Path::body(),
            &format!("{} required for {source_type} monitors", missing.join(", ")),
            body.clone(),
        );
        return false;
    }
    true
}

/// The problems of a `DeliveryConfigEntry`, as `validation_message` joins them: `<field>: <why>`.
/// `kinds`: the kinds a delivery config may name ([`Receivers::kinds`]).
fn entry_problems(raw: &Map<String, Value>, kinds: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    let kinds: Vec<&str> = kinds.iter().map(String::as_str).collect();
    let mut known = vec![
        "type",
        "repeat_interval_seconds",
        "repeatIntervalSeconds",
        "config",
    ];
    known.extend(&kinds);
    let mut issues = Issues::new();
    let root = Path::default();
    let raw_value = Value::Object(raw.clone());
    if let Some((at, value)) = v::required(&mut issues, &root, &raw_value, "type", "type") {
        literal(&mut issues, &at, value, &kinds);
    }
    if let Some((key, value)) = v::field(raw, "repeatIntervalSeconds", "repeat_interval_seconds") {
        if !value.is_null() {
            let at = root.key(key);
            if let Some(n) = lax_int(&mut issues, &at, value) {
                int_bounds(&mut issues, &at, value, n, Some(60), None);
            }
        }
    }
    if let Some(config) = raw.get("config") {
        dict(&mut issues, &root.key("config"), config);
    }
    for issue in issues.into_vec() {
        let place: Vec<String> = issue
            .loc
            .iter()
            .map(|part| match part {
                crate::validation::Loc::Key(key) if known.contains(&key.as_str()) => key.clone(),
                crate::validation::Loc::Key(_) => "<key>".to_owned(),
                crate::validation::Loc::Index(index) => index.to_string(),
            })
            .collect();
        let place = if place.is_empty() {
            "body".to_owned()
        } else {
            place.join(".")
        };
        problems.push(format!("{place}: {}", issue.msg));
    }
    problems
}

/// `_validate_delivery_configs`: each entry's own fields, then its config for its type, as the
/// installation's receivers check it. Returns false when a problem was found (it is in `issues`).
/// `allowed`: the non-public networks the installation lets webhooks reach.
fn check_delivery_configs(
    issues: &mut Issues,
    body: &Value,
    configs: &[Value],
    allowed: &[Network],
    receivers: &dyn Receivers,
) -> bool {
    let kinds = receivers.kinds(Place::Monitor);
    for (index, raw) in configs.iter().enumerate() {
        let Some(entry) = raw.as_object() else {
            continue;
        };
        let problems = entry_problems(entry, &kinds);
        if !problems.is_empty() {
            issues.value_error(
                &Path::body(),
                &format!("deliveryConfigs[{index}]: {}", problems.join("; ")),
                body.clone(),
            );
            return false;
        }
        let config = match entry.get("config") {
            Some(Value::Object(config)) => config.clone(),
            _ => Map::new(),
        };
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if !receivers.check_delivery_config(issues, body, kind, &config, allowed) {
            return false;
        }
    }
    true
}

/// A monitor's delivery config of `kind` checked as `MonitorCreate` checks it: a Slack channel is
/// named; a webhook's address, secret and headers are text and the address is one this server may
/// send to (`allowed`: the non-public networks the installation lets webhooks reach). False when a
/// problem was found (it is in `issues`). The default of
/// [`crate::receivers::Receivers::check_delivery_config`].
pub(crate) fn delivery_config_checked(
    issues: &mut Issues,
    body: &Value,
    kind: &str,
    config: &Map<String, Value>,
    allowed: &[Network],
) -> bool {
    let config_value = Value::Object(config.clone());
    match kind {
        "slack" => match config.get("channel") {
            None => {
                issues.missing(&top("channel"), config_value);
                return false;
            }
            Some(Value::String(channel)) if py_strip(channel).is_empty() => {
                issues.value_error(
                    &top("channel"),
                    "channel must name a Slack channel",
                    Value::String(channel.clone()),
                );
                return false;
            }
            Some(Value::String(_)) => {}
            Some(other) => {
                issues.push(
                    "string_type",
                    &top("channel"),
                    "Input should be a valid string",
                    other.clone(),
                    None,
                );
                return false;
            }
        },
        "webhook" => {
            let before = issues.len();
            let url = match config.get("url") {
                None => {
                    issues.missing(&top("url"), config_value.clone());
                    None
                }
                Some(Value::String(url)) => Some(url.clone()),
                Some(other) => {
                    issues.push(
                        "string_type",
                        &top("url"),
                        "Input should be a valid string",
                        other.clone(),
                        None,
                    );
                    None
                }
            };
            if let Some((key, value)) = v::field(config, "hmacSecret", "hmac_secret") {
                if !value.is_null() && !value.is_string() {
                    issues.push(
                        "string_type",
                        &top(key),
                        "Input should be a valid string",
                        value.clone(),
                        None,
                    );
                }
            }
            let mut parsed_headers: Option<&Map<String, Value>> = None;
            match config.get("headers") {
                None | Some(Value::Null) => {}
                Some(Value::Object(headers)) => {
                    for (name, value) in headers {
                        if !value.is_string() {
                            issues.push(
                                "string_type",
                                &top("headers").key(name),
                                "Input should be a valid string",
                                value.clone(),
                                None,
                            );
                        }
                    }
                    parsed_headers = Some(headers);
                }
                Some(other) => {
                    issues.push(
                        "dict_type",
                        &top("headers"),
                        "Input should be a valid dictionary",
                        other.clone(),
                        None,
                    );
                }
            }
            if issues.len() != before {
                return false;
            }
            if let Err(why) = check_webhook_url_written(&url.unwrap_or_default(), allowed) {
                issues.value_error(&Path::body(), &why, body.clone());
                return false;
            }
            if let Some(headers) = parsed_headers {
                if let Err(why) = super::monitors_receivers::check_reserved_webhook_headers(headers)
                {
                    issues.value_error(&Path::body(), &why, body.clone());
                    return false;
                }
            }
        }
        // Email recipients are not checked here: this server refuses email delivery whole.
        _ => {}
    }
    true
}

// ── Bodies ──

fn missing_body() -> ApiError {
    let mut issues = Issues::new();
    issues.missing(&Path::body(), Value::Null);
    ApiError::validation(issues.into_vec())
}

/// `POST /monitors/`'s body, checked as `MonitorCreate` checks it, its delivery configs as the
/// installation's receivers check them.
pub(crate) fn create_body(
    body: Option<&Value>,
    allowed: &[Network],
    receivers: &dyn Receivers,
) -> Result<CreateMonitor, ApiError> {
    let Some(body) = body else {
        return Err(missing_body());
    };
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let name = v::required(&mut issues, &root, body, "name", "name")
        .and_then(|(here, value)| v::string(&mut issues, &here, value, Some(1), Some(255)));
    let description = optional(
        object,
        &root,
        "description",
        "description",
        |here, value| v::string(&mut issues, here, value, None, Some(2000)),
    );
    let severity = defaulted(
        object,
        &root,
        "severity",
        "severity",
        "warning".to_owned(),
        |here, value| literal(&mut issues, here, value, &SEVERITIES),
    );
    let source_type = v::required(&mut issues, &root, body, "sourceType", "source_type")
        .and_then(|(here, value)| literal(&mut issues, &here, value, &SOURCE_TYPES));
    let source_config = v::required(&mut issues, &root, body, "sourceConfig", "source_config")
        .and_then(|(here, value)| source_config_field(&mut issues, &here, value));
    let window = optional(
        object,
        &root,
        "evaluationWindowSeconds",
        "evaluation_window_seconds",
        |here, value| window_field(&mut issues, here, value),
    );
    let cadence = optional(
        object,
        &root,
        "cadenceSeconds",
        "cadence_seconds",
        |here, value| cadence_field(&mut issues, here, value),
    );
    let threshold = optional(object, &root, "threshold", "threshold", |here, value| {
        threshold_field(&mut issues, here, value)
    });
    let for_seconds = defaulted(
        object,
        &root,
        "forSeconds",
        "for_seconds",
        0,
        |here, value| lax_int(&mut issues, here, value),
    );
    let recovery = defaulted(
        object,
        &root,
        "recoveryForSeconds",
        "recovery_for_seconds",
        0,
        |here, value| {
            int_field(
                &mut issues,
                here,
                value,
                Some(0),
                Some(MAX_RECOVERY_FOR_SECONDS),
            )
        },
    );
    let enabled = defaulted(object, &root, "enabled", "enabled", true, |here, value| {
        lax_bool(&mut issues, here, value)
    });
    let labels = defaulted(
        object,
        &root,
        "labels",
        "labels",
        json!({}),
        |here, value| labels_field(&mut issues, here, value),
    );
    let group_by_keys = defaulted(
        object,
        &root,
        "groupByKeys",
        "group_by_keys",
        Vec::new(),
        |here, value| group_keys_field(&mut issues, here, value),
    );
    let delivery_configs = defaulted(
        object,
        &root,
        "deliveryConfigs",
        "delivery_configs",
        Vec::new(),
        |here, value| configs_field(&mut issues, here, value),
    );
    let group_ids = defaulted(
        object,
        &root,
        "notificationGroupIds",
        "notification_group_ids",
        Vec::new(),
        |here, value| {
            strings_field(
                &mut issues,
                here,
                value,
                Some(MAX_MONITOR_NOTIFICATION_GROUPS),
            )
        },
    );
    let no_data = optional(
        object,
        &root,
        "noDataBehavior",
        "no_data_behavior",
        |here, value| literal(&mut issues, here, value, &NO_DATA_BEHAVIORS),
    );
    let no_data_threshold = defaulted(
        object,
        &root,
        "noDataThresholdSeconds",
        "no_data_threshold_seconds",
        DEFAULT_NO_DATA_THRESHOLD_SECONDS,
        |here, value| {
            int_field(
                &mut issues,
                here,
                value,
                Some(60),
                Some(MAX_NO_DATA_THRESHOLD_SECONDS),
            )
        },
    );
    let group_expiry = defaulted(
        object,
        &root,
        "groupExpirySeconds",
        "group_expiry_seconds",
        DEFAULT_GROUP_EXPIRY_SECONDS,
        |here, value| {
            int_field(
                &mut issues,
                here,
                value,
                Some(MIN_GROUP_EXPIRY_SECONDS),
                Some(MAX_GROUP_EXPIRY_SECONDS),
            )
        },
    );
    issues.finish()?;
    let (
        Some(name),
        Some(description),
        Some(severity),
        Some(source_type),
        Some(source_config),
        Some(window),
        Some(cadence),
        Some(threshold),
        Some(for_seconds),
        Some(recovery),
        Some(enabled),
        Some(labels),
        Some(group_by_keys),
        Some(delivery_configs),
        Some(group_ids),
        Some(no_data),
        Some(no_data_threshold),
        Some(group_expiry),
    ) = (
        name,
        description,
        severity,
        source_type,
        source_config,
        window,
        cadence,
        threshold,
        for_seconds,
        recovery,
        enabled,
        labels,
        group_by_keys,
        delivery_configs,
        group_ids,
        no_data,
        no_data_threshold,
        group_expiry,
    )
    else {
        return Err(ApiError::internal());
    };
    // The model's own checks, in their order; the first that refuses ends them.
    let mut issues = Issues::new();
    if for_seconds < 0 {
        issues.value_error(&root, "forSeconds must be >= 0", body.clone());
        return Err(ApiError::validation(issues.into_vec()));
    }
    if for_seconds > 86_400 {
        issues.value_error(&root, "forSeconds must be <= 86400 (24h)", body.clone());
        return Err(ApiError::validation(issues.into_vec()));
    }
    if source_type == "template" && !check_template_source(&mut issues, &source_config) {
        return Err(ApiError::validation(issues.into_vec()));
    }
    if !check_template_fields(
        &mut issues,
        body,
        &source_type,
        threshold.is_some(),
        window.is_some(),
        cadence,
    ) {
        return Err(ApiError::validation(issues.into_vec()));
    }
    if !check_delivery_configs(&mut issues, body, &delivery_configs, allowed, receivers) {
        return Err(ApiError::validation(issues.into_vec()));
    }
    Ok(CreateMonitor {
        name,
        description,
        severity,
        source_type,
        source_config,
        evaluation_window_seconds: window,
        cadence_seconds: cadence,
        threshold,
        for_seconds,
        recovery_for_seconds: recovery,
        enabled,
        labels,
        group_by_keys,
        delivery_configs,
        notification_group_ids: group_ids,
        no_data_behavior: no_data,
        no_data_threshold_seconds: no_data_threshold,
        group_expiry_seconds: group_expiry,
    })
}

/// `POST /monitors/preview`'s body, checked as `MonitorPreviewRequest` checks it. Its
/// `backtestWindowDays` is checked and then ignored, as the hosted API ignores it.
pub(crate) fn preview_body(body: Option<&Value>) -> Result<PreviewMonitor, ApiError> {
    let Some(body) = body else {
        return Err(missing_body());
    };
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let source_type = v::required(&mut issues, &root, body, "sourceType", "source_type")
        .and_then(|(here, value)| literal(&mut issues, &here, value, &SOURCE_TYPES));
    let source_config = v::required(&mut issues, &root, body, "sourceConfig", "source_config")
        .and_then(|(here, value)| source_config_field(&mut issues, &here, value));
    let name = optional(object, &root, "name", "name", |here, value| {
        v::string(&mut issues, here, value, None, None)
    });
    let severity = optional(object, &root, "severity", "severity", |here, value| {
        literal(&mut issues, here, value, &SEVERITIES)
    });
    let threshold = optional(object, &root, "threshold", "threshold", |here, value| {
        threshold_field(&mut issues, here, value)
    });
    let cadence = optional(
        object,
        &root,
        "cadenceSeconds",
        "cadence_seconds",
        |here, value| cadence_field(&mut issues, here, value),
    );
    let window = optional(
        object,
        &root,
        "evaluationWindowSeconds",
        "evaluation_window_seconds",
        |here, value| window_field(&mut issues, here, value),
    );
    let for_seconds = defaulted(
        object,
        &root,
        "forSeconds",
        "for_seconds",
        0,
        |here, value| lax_int(&mut issues, here, value),
    );
    let backtest_days = defaulted(
        object,
        &root,
        "backtestWindowDays",
        "backtest_window_days",
        7,
        |here, value| int_field(&mut issues, here, value, Some(1), Some(30)),
    );
    let group_by_keys = defaulted(
        object,
        &root,
        "groupByKeys",
        "group_by_keys",
        Vec::new(),
        |here, value| group_keys_field(&mut issues, here, value),
    );
    issues.finish()?;
    let (
        Some(source_type),
        Some(source_config),
        Some(name),
        Some(severity),
        Some(threshold),
        Some(cadence),
        Some(window),
        Some(for_seconds),
        Some(_),
        Some(group_by_keys),
    ) = (
        source_type,
        source_config,
        name,
        severity,
        threshold,
        cadence,
        window,
        for_seconds,
        backtest_days,
        group_by_keys,
    )
    else {
        return Err(ApiError::internal());
    };
    let mut issues = Issues::new();
    if !check_template_fields(
        &mut issues,
        body,
        &source_type,
        threshold.is_some(),
        window.is_some(),
        cadence,
    ) {
        return Err(ApiError::validation(issues.into_vec()));
    }
    Ok(PreviewMonitor {
        source_type,
        source_config,
        name,
        severity,
        threshold,
        cadence_seconds: cadence,
        evaluation_window_seconds: window,
        for_seconds,
        group_by_keys,
    })
}

/// `PUT /monitors/{monitor_id}`'s body, checked as `MonitorUpdate` checks it, its delivery configs
/// as the installation's receivers check them.
pub(crate) fn update_body(
    body: Option<&Value>,
    allowed: &[Network],
    receivers: &dyn Receivers,
) -> Result<UpdateMonitor, ApiError> {
    let Some(body) = body else {
        return Err(missing_body());
    };
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let name = optional(object, &root, "name", "name", |here, value| {
        v::string(&mut issues, here, value, Some(1), Some(255))
    });
    let description = optional(
        object,
        &root,
        "description",
        "description",
        |here, value| v::string(&mut issues, here, value, None, Some(2000)),
    );
    let severity = optional(object, &root, "severity", "severity", |here, value| {
        literal(&mut issues, here, value, &SEVERITIES)
    });
    let source_type = optional(object, &root, "sourceType", "source_type", |here, value| {
        literal(&mut issues, here, value, &SOURCE_TYPES)
    });
    let source_config = optional(
        object,
        &root,
        "sourceConfig",
        "source_config",
        |here, value| source_config_field(&mut issues, here, value),
    );
    let window = optional(
        object,
        &root,
        "evaluationWindowSeconds",
        "evaluation_window_seconds",
        |here, value| window_field(&mut issues, here, value),
    );
    let cadence = optional(
        object,
        &root,
        "cadenceSeconds",
        "cadence_seconds",
        |here, value| cadence_field(&mut issues, here, value),
    );
    let threshold = optional(object, &root, "threshold", "threshold", |here, value| {
        threshold_field(&mut issues, here, value)
    });
    let for_seconds = optional(object, &root, "forSeconds", "for_seconds", |here, value| {
        let n = lax_int(&mut issues, here, value)?;
        if n < 0 {
            issues.value_error(here, "forSeconds must be >= 0", value.clone());
            return None;
        }
        if n > 86_400 {
            issues.value_error(here, "forSeconds must be <= 86400 (24h)", value.clone());
            return None;
        }
        Some(n)
    });
    let recovery = optional(
        object,
        &root,
        "recoveryForSeconds",
        "recovery_for_seconds",
        |here, value| {
            int_field(
                &mut issues,
                here,
                value,
                Some(0),
                Some(MAX_RECOVERY_FOR_SECONDS),
            )
        },
    );
    let enabled = optional(object, &root, "enabled", "enabled", |here, value| {
        lax_bool(&mut issues, here, value)
    });
    let labels = optional(object, &root, "labels", "labels", |here, value| {
        labels_field(&mut issues, here, value)
    });
    let group_by_keys = optional(
        object,
        &root,
        "groupByKeys",
        "group_by_keys",
        |here, value| group_keys_field(&mut issues, here, value),
    );
    let delivery_configs = optional(
        object,
        &root,
        "deliveryConfigs",
        "delivery_configs",
        |here, value| configs_field(&mut issues, here, value),
    );
    let group_ids = optional(
        object,
        &root,
        "notificationGroupIds",
        "notification_group_ids",
        |here, value| {
            strings_field(
                &mut issues,
                here,
                value,
                Some(MAX_MONITOR_NOTIFICATION_GROUPS),
            )
        },
    );
    let no_data = optional(
        object,
        &root,
        "noDataBehavior",
        "no_data_behavior",
        |here, value| literal(&mut issues, here, value, &NO_DATA_BEHAVIORS),
    );
    let no_data_threshold = optional(
        object,
        &root,
        "noDataThresholdSeconds",
        "no_data_threshold_seconds",
        |here, value| {
            int_field(
                &mut issues,
                here,
                value,
                Some(60),
                Some(MAX_NO_DATA_THRESHOLD_SECONDS),
            )
        },
    );
    let group_expiry = optional(
        object,
        &root,
        "groupExpirySeconds",
        "group_expiry_seconds",
        |here, value| {
            int_field(
                &mut issues,
                here,
                value,
                Some(MIN_GROUP_EXPIRY_SECONDS),
                Some(MAX_GROUP_EXPIRY_SECONDS),
            )
        },
    );
    let expected_updated_at = optional(
        object,
        &root,
        "expectedUpdatedAt",
        "expected_updated_at",
        |here, value| v::datetime(&mut issues, here, value),
    );
    issues.finish()?;
    let update = (|| {
        Some(UpdateMonitor {
            name: name?,
            description: description?,
            severity: severity?,
            source_type: source_type?,
            source_config: source_config?,
            evaluation_window_seconds: window?,
            cadence_seconds: cadence?,
            threshold: threshold?,
            for_seconds: for_seconds?,
            recovery_for_seconds: recovery?,
            enabled: enabled?,
            labels: labels?,
            group_by_keys: group_by_keys?,
            delivery_configs: delivery_configs?,
            notification_group_ids: group_ids?,
            no_data_behavior: no_data?,
            no_data_threshold_seconds: no_data_threshold?,
            group_expiry_seconds: group_expiry?,
            expected_updated_at: expected_updated_at?,
        })
    })()
    .ok_or_else(ApiError::internal)?;
    // The model's own checks, in their order.
    let mut issues = Issues::new();
    if update.source_type.is_some() && update.source_config.is_none() {
        issues.value_error(
            &root,
            "Updating sourceType requires sourceConfig in the same request \u{2014} the existing \
             sourceConfig is shaped for the old type and would not compile.",
            body.clone(),
        );
        return Err(ApiError::validation(issues.into_vec()));
    }
    if let (Some("template"), Some(config)) =
        (update.source_type.as_deref(), update.source_config.as_ref())
    {
        if !check_template_source(&mut issues, config) {
            return Err(ApiError::validation(issues.into_vec()));
        }
    }
    if let Some(configs) = &update.delivery_configs {
        if !check_delivery_configs(&mut issues, body, configs, allowed, receivers) {
            return Err(ApiError::validation(issues.into_vec()));
        }
    }
    Ok(update)
}

/// `POST /monitors/presets/expand`'s body, checked as `MonitorPresetExpandRequest` checks it.
pub(crate) fn expand_body(body: Option<&Value>) -> Result<ExpandPreset, ApiError> {
    let Some(body) = body else {
        return Err(missing_body());
    };
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let preset_id = v::required(&mut issues, &root, body, "presetId", "preset_id")
        .and_then(|(here, value)| v::string(&mut issues, &here, value, Some(1), Some(64)));
    let params = defaulted(
        object,
        &root,
        "params",
        "params",
        json!({}),
        |here, value| dict(&mut issues, here, value).map(|_| value.clone()),
    );
    let threshold = v::required(&mut issues, &root, body, "threshold", "threshold")
        .and_then(|(here, value)| threshold_parts(&mut issues, &here, value));
    let window = v::required(
        &mut issues,
        &root,
        body,
        "evaluationWindowSeconds",
        "evaluation_window_seconds",
    )
    .and_then(|(here, value)| int_field(&mut issues, &here, value, Some(60), Some(2_592_000)));
    let cadence = v::required(
        &mut issues,
        &root,
        body,
        "cadenceSeconds",
        "cadence_seconds",
    )
    .and_then(|(here, value)| lax_int(&mut issues, &here, value));
    let group_by_keys = defaulted(
        object,
        &root,
        "groupByKeys",
        "group_by_keys",
        Vec::new(),
        |here, value| strings_field(&mut issues, here, value, None),
    );
    issues.finish()?;
    let (
        Some(preset_id),
        Some(params),
        Some((comparator, value)),
        Some(window),
        Some(cadence),
        Some(keys),
    ) = (preset_id, params, threshold, window, cadence, group_by_keys)
    else {
        return Err(ApiError::internal());
    };
    Ok(ExpandPreset {
        preset_id,
        params,
        comparator,
        // NaN and infinities kept: the expansion refuses them with the hosted repair text.
        value,
        evaluation_window_seconds: window,
        cadence_seconds: cadence,
        group_by_keys: keys,
    })
}

/// `POST /monitors/{monitor_id}/silence`'s body, checked as `SilenceMonitorRequest` checks it.
pub(crate) fn silence_body(body: Option<&Value>) -> Result<Silence, ApiError> {
    let Some(body) = body else {
        return Err(missing_body());
    };
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let until = v::required(&mut issues, &root, body, "silencedUntil", "silenced_until")
        .and_then(|(here, value)| v::datetime(&mut issues, &here, value));
    let reason = optional(object, &root, "reason", "reason", |here, value| {
        v::string(&mut issues, here, value, None, Some(1000))
    });
    issues.finish()?;
    match (until, reason) {
        (Some(silenced_until), Some(reason)) => Ok(Silence {
            silenced_until,
            reason,
        }),
        _ => Err(ApiError::internal()),
    }
}

/// The body of a manual resolve or a re-dispatch, checked as `ResolveFiringRequest` and
/// `RedispatchFiringRequest` (the same fields) check it: an optional `reason` of at most 500
/// characters.
pub(crate) fn firing_action_body(body: Option<&Value>) -> Result<FiringAction, ApiError> {
    let Some(body) = body else {
        return Err(missing_body());
    };
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let reason = optional(object, &root, "reason", "reason", |here, value| {
        v::string(&mut issues, here, value, None, Some(500))
    });
    issues.finish()?;
    match reason {
        Some(reason) => Ok(FiringAction { reason }),
        None => Err(ApiError::internal()),
    }
}

// ── Queries ──

/// The firings list's `limit` (1 to 200, 50) and `offset` (0 or more).
pub(crate) fn page_query(values: &HashMap<String, String>, issues: &mut Issues) -> (i64, i64) {
    let limit = v::query_int(issues, "limit", values, 50, Some(1), Some(200));
    let offset = v::query_int(issues, "offset", values, 0, Some(0), None);
    (limit, offset)
}

/// An optional boolean query parameter: absent is `None`.
pub(crate) fn optional_query_bool(
    issues: &mut Issues,
    name: &str,
    values: &HashMap<String, String>,
) -> Option<bool> {
    values
        .contains_key(name)
        .then(|| v::query_bool(issues, name, values, false))
}

/// An optional query parameter that must be a time with its offset.
pub(crate) fn aware_datetime_query(
    issues: &mut Issues,
    name: &str,
    values: &HashMap<String, String>,
) -> Option<DateTime<Utc>> {
    let raw = values.get(name)?;
    let at = Path::query(name);
    let value = Value::String(raw.clone());
    let parsed = v::datetime(issues, &at, &value)?;
    if !has_offset(raw) {
        issues.push(
            "timezone_aware",
            &at,
            "Input should have timezone info",
            value,
            None,
        );
        return None;
    }
    Some(parsed)
}

/// Whether time text names its offset (`Z` or `±hh:mm`), or is Unix time, which is UTC.
fn has_offset(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed
        .trim_start_matches('-')
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b'.')
    {
        return true;
    }
    if trimmed.ends_with(['Z', 'z']) {
        return true;
    }
    // An offset after the time part: the last `+` or `-` past the date's own dashes.
    trimmed
        .get(10..)
        .is_some_and(|time| time.contains('+') || time.contains('-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receivers::ServerReceivers;

    fn problems(error: ApiError) -> Value {
        error.body()["detail"].clone()
    }

    #[test]
    fn a_template_monitor_needs_its_fields_and_the_ladder() {
        let base = json!({"name": "m", "sourceType": "template",
            "sourceConfig": {"templateId": "llm_latency"},
            "threshold": {"comparator": "gt", "value": 1},
            "evaluationWindowSeconds": 300, "cadenceSeconds": 7200});
        let refused = problems(create_body(Some(&base), &[], &ServerReceivers).unwrap_err());
        assert_eq!(refused[0]["loc"], json!(["body"]));
        assert_eq!(
            refused[0]["msg"],
            "Value error, cadenceSeconds must be one of (60, 300, 900, 3600) for template monitors \
             (got 7200); (7200, 21600) are for condition monitors"
        );
        let mut without = base.clone();
        without["cadenceSeconds"] = json!(60);
        without["threshold"] = Value::Null;
        let refused = problems(create_body(Some(&without), &[], &ServerReceivers).unwrap_err());
        assert_eq!(
            refused[0]["msg"],
            "Value error, threshold required for template monitors"
        );
        let mut no_id = base.clone();
        no_id["sourceConfig"] = json!({"params": {}});
        no_id["cadenceSeconds"] = json!(60);
        let refused = problems(create_body(Some(&no_id), &[], &ServerReceivers).unwrap_err());
        assert_eq!(refused[0]["loc"], json!(["body", "templateId"]));
        assert_eq!(refused[0]["type"], "missing");
    }

    #[test]
    fn field_problems_come_in_the_models_order() {
        let body = json!({"name": "m", "sourceType": "condition", "sourceConfig": {},
            "cadenceSeconds": 7, "evaluationWindowSeconds": 5});
        let refused = problems(create_body(Some(&body), &[], &ServerReceivers).unwrap_err());
        assert_eq!(
            refused[0]["loc"],
            json!(["body", "evaluationWindowSeconds"])
        );
        assert_eq!(refused[1]["loc"], json!(["body", "cadenceSeconds"]));
        assert_eq!(
            refused[1]["msg"],
            "Value error, cadenceSeconds must be one of (60, 300, 900, 3600), or (7200, 21600) for a \
             condition monitor (got 7)"
        );
    }

    #[test]
    fn a_delivery_config_is_checked_for_its_type() {
        let body = json!({"name": "m", "sourceType": "condition", "sourceConfig": {},
            "deliveryConfigs": [{"type": "pager"}]});
        let refused = problems(create_body(Some(&body), &[], &ServerReceivers).unwrap_err());
        assert_eq!(
            refused[0]["msg"],
            "Value error, deliveryConfigs[0]: type: Input should be 'slack', 'webhook', 'email', \
             'mcp_only' or 'managed_monitors'"
        );
        let body = json!({"name": "m", "sourceType": "condition", "sourceConfig": {},
            "deliveryConfigs": [{"type": "webhook", "config": {"url": "http://x"}}]});
        let refused = problems(create_body(Some(&body), &[], &ServerReceivers).unwrap_err());
        assert_eq!(
            refused[0]["msg"],
            "Value error, webhook URL must use https:// (got scheme 'http')"
        );
    }

    #[test]
    fn an_update_needs_a_source_config_with_a_new_source_type() {
        let refused = problems(
            update_body(
                Some(&json!({"sourceType": "template"})),
                &[],
                &ServerReceivers,
            )
            .unwrap_err(),
        );
        assert_eq!(refused[0]["loc"], json!(["body"]));
        let refused = problems(
            update_body(
                Some(&json!({"sourceType": "template", "sourceConfig": {}})),
                &[],
                &ServerReceivers,
            )
            .unwrap_err(),
        );
        assert_eq!(refused[0]["loc"], json!(["body", "templateId"]));
    }

    #[test]
    fn times_with_and_without_offsets() {
        assert!(has_offset("2026-12-01T00:00:00Z"));
        assert!(has_offset("2026-12-01T00:00:00+02:00"));
        assert!(has_offset("2026-12-01T00:00:00-05:00"));
        assert!(has_offset("1764547200"));
        assert!(!has_offset("2026-12-01T00:00:00"));
        assert!(!has_offset("2026-12-01"));
    }
}
