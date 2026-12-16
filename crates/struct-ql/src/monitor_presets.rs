//! Condition presets: a template monitor's form expanded into the
//! condition document its checks run, with each template's parameter checks
//! (`validate_params`).
//!
//! A template monitor stores its form (template id, params, threshold, window, cadence, group keys),
//! and every check expands it again (`template_condition`), so the expansion is on the check path.
//! Ported: `template_condition`, `expand_preset` and every preset's build, the templates' parameter
//! checks, `canonical_source_config`, and the admission steps a preset document can fail
//! (`_window_seconds`'s bounds). The document then reads through [`Monitor::from_json`], where
//! Python runs `validate_condition`; the save-time compile check is the evaluation's own
//! `check_condition`.

use crate::contract::Monitor;
use crate::json::{object, Json};
use crate::monitor_conditions::{issue, ConditionSource, ConditionSourceError, PresetRef};
use crate::parse::{print_filter, FilterNode, Value};
use crate::pyfmt::{parse_float, str_repr, strip};

/// `monitor_presets._COMPARATOR_TO_OP`.
fn comparator_op(comparator: &str) -> Option<&'static str> {
    Some(match comparator {
        "gt" => ">",
        "gte" => ">=",
        "lt" => "<",
        "lte" => "<=",
        "eq" => "==",
        "neq" => "!=",
        _ => return None,
    })
}

/// `monitor_conditions.CONDITION_CADENCE_SECONDS`, by seconds.
fn cadence_name(seconds: i64) -> Option<&'static str> {
    Some(match seconds {
        60 => "1m",
        300 => "5m",
        900 => "15m",
        3600 => "1h",
        7200 => "2h",
        21600 => "6h",
        _ => return None,
    })
}

/// `monitor_conditions._MIN_WINDOW_SECONDS` and `_MAX_WINDOW_SECONDS`.
const MIN_WINDOW_SECONDS: i64 = 60;
const MAX_WINDOW_SECONDS: i64 = 30 * 86_400;

/// `monitor_presets.OBSERVATION_HEALTH_KEYS`.
pub const OBSERVATION_HEALTH_KEYS: [&str; 2] = [
    "struct.observations.stream_id",
    "struct.observations.condition_key",
];
/// `monitor_presets.OBSERVATION_FAILURE_REASONS`.
const OBSERVATION_FAILURE_REASONS: [&str; 7] = [
    "target_pending",
    "incompatible",
    "runtime_conflict",
    "capacity_rejected",
    "installation_failed",
    "configuration_forbidden",
    "configuration_unavailable",
];
/// `deprecated_model_usage._INFERENCE_OPERATIONS`.
const INFERENCE_OPERATIONS: [&str; 4] =
    ["chat", "generate_content", "text_completion", "embeddings"];

/// A preset (`monitor_presets.Preset`): its id, version and the one group key its template offered.
struct Preset {
    id: &'static str,
    version: i64,
    axis: Option<&'static str>,
    /// Condition-only presets (no legacy template) have a form of their own and no template path.
    has_form: bool,
}

/// `monitor_presets.PRESETS`, in Python's order.
const PRESETS: [Preset; 7] = [
    Preset {
        id: "llm_error_rate",
        version: 2,
        axis: Some("gen_ai.provider.name"),
        has_form: false,
    },
    Preset {
        id: "llm_latency",
        version: 2,
        axis: Some("gen_ai.provider.name"),
        has_form: false,
    },
    Preset {
        id: "token_usage",
        version: 2,
        axis: Some("gen_ai.request.model"),
        has_form: false,
    },
    Preset {
        id: "tool_error_rate",
        version: 2,
        axis: Some("gen_ai.tool.name"),
        has_form: false,
    },
    Preset {
        id: "deprecated_model_usage",
        version: 2,
        axis: Some("gen_ai.request.model"),
        has_form: false,
    },
    Preset {
        id: "conversation_turns",
        version: 2,
        axis: Some("gen_ai.conversation.id"),
        has_form: false,
    },
    Preset {
        id: "observation_health",
        version: 2,
        axis: None,
        has_form: true,
    },
];

fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

fn refuse(path: &str, problem: &str, fix: &str) -> ConditionSourceError {
    ConditionSourceError::new(vec![issue(path, problem, fix)])
}

/// A dict as Python's `dict()` makes it of a JSON value: key -> value, in first-insertion order. A
/// key is text, or (from a list of pairs) a number, a boolean or null.
pub type Params = [(Json, Json)];

/// The value under the text key `name` (a key that isn't text never is a name).
fn param<'a>(params: &'a Params, name: &str) -> Option<&'a Json> {
    params
        .iter()
        .find(|(k, _)| matches!(k, Json::Str(t) if t == name))
        .map(|(_, v)| v)
}

/// A JSON object's member, the way Python's `dict.get` reads it.
fn member<'a>(items: &'a [(String, Json)], name: &str) -> Option<&'a Json> {
    items.iter().find(|(k, _)| k == name).map(|(_, v)| v)
}

/// Python's `==` between two dict keys: text with text, numbers and booleans by value
/// (`1 == 1.0 == True`, exactly: a float equals an integer only when it is that integer), `None`
/// with `None`.
fn same_key(a: &Json, b: &Json) -> bool {
    let whole = |j: &Json| -> Option<i128> {
        match j {
            Json::Int(i) => Some(*i),
            Json::Bool(b) => Some(i128::from(*b)),
            _ => None,
        }
    };
    let float_is = |f: f64, i: i128| f.fract() == 0.0 && crate::value::truncated_i128(f) == Some(i);
    match (a, b) {
        (Json::Str(x), Json::Str(y)) => x == y,
        (Json::Null, Json::Null) => true,
        (Json::Float(x), Json::Float(y)) => x == y,
        (Json::Float(f), other) | (other, Json::Float(f)) => {
            whole(other).is_some_and(|i| float_is(*f, i))
        }
        _ => matches!((whole(a), whole(b)), (Some(x), Some(y)) if x == y),
    }
}

/// `dict(value or {})`: an object as it is; a list of pairs (each a two-item list, a two-character
/// text or a two-key object, Python iterating them), a repeated key keeping its first place and its
/// last value; nothing for a falsy value. Err: the `TypeError` or `ValueError` Python raises.
pub fn py_dict(value: &Json) -> Result<Vec<(Json, Json)>, ConditionSourceError> {
    if !value.truthy() {
        return Ok(Vec::new());
    }
    let elements = match value {
        Json::Object(items) => {
            return Ok(items
                .iter()
                .map(|(k, v)| (Json::Str(k.clone()), v.clone()))
                .collect())
        }
        Json::Array(elements) => elements,
        Json::Str(_) => {
            // Its first character is a one-item sequence.
            return Err(ConditionSourceError::raised(
                "ValueError",
                "dictionary update sequence element #0 has length 1; 2 is required".into(),
            ));
        }
        other => {
            return Err(ConditionSourceError::raised(
                "TypeError",
                format!("'{}' object is not iterable", other.py_type()),
            ))
        }
    };
    let mut out: Vec<(Json, Json)> = Vec::new();
    for (n, element) in elements.iter().enumerate() {
        let pair: Vec<Json> = match element {
            Json::Array(items) => items.clone(),
            Json::Str(text) => text.chars().map(|c| Json::Str(c.to_string())).collect(),
            Json::Object(items) => items.iter().map(|(k, _)| Json::Str(k.clone())).collect(),
            _ => {
                return Err(ConditionSourceError::raised(
                    "TypeError",
                    format!("cannot convert dictionary update sequence element #{n} to a sequence"),
                ))
            }
        };
        let [key, value] = <[Json; 2]>::try_from(pair).map_err(|pair| {
            ConditionSourceError::raised(
                "ValueError",
                format!(
                    "dictionary update sequence element #{n} has length {}; 2 is required",
                    pair.len()
                ),
            )
        })?;
        if matches!(key, Json::Array(_) | Json::Object(_)) {
            return Err(ConditionSourceError::raised(
                "TypeError",
                format!("unhashable type: '{}'", key.py_type()),
            ));
        }
        match out.iter_mut().find(|(k, _)| same_key(k, &key)) {
            Some(slot) => slot.1 = value,
            None => out.push((key, value)),
        }
    }
    Ok(out)
}

/// `float(value)`. Err: the `ValueError` or `TypeError` Python raises.
fn py_float(value: &Json) -> Result<f64, ConditionSourceError> {
    match value {
        Json::Int(i) => Ok(*i as f64),
        Json::Float(f) => Ok(*f),
        Json::Bool(b) => Ok(f64::from(u8::from(*b))),
        Json::Str(s) => parse_float(s).ok_or_else(|| {
            ConditionSourceError::raised(
                "ValueError",
                format!("could not convert string to float: {}", str_repr(s)),
            )
        }),
        other => Err(ConditionSourceError::raised(
            "TypeError",
            format!(
                "float() argument must be a string or a real number, not '{}'",
                other.py_type()
            ),
        )),
    }
}

/// `monitor_presets._choice`: `str(params.get(name) or default)`.
fn choice(params: &Params, name: &str, default: &str) -> String {
    match param(params, name) {
        Some(v) if v.truthy() => v.py_str(),
        _ => default.to_string(),
    }
}

// --------------------------------------------------------------------------- template params

/// The templates' `validate_params` (`MonitorTemplateError`'s text).
fn validate_params(preset_id: &str, params: &Params) -> Result<(), String> {
    match preset_id {
        "conversation_turns" => {
            if let Some(v) = param(params, "min_turns_to_alert") {
                let n = require_int(v, "min_turns_to_alert", 0)?;
                if int_text_cmp(&n, 0).is_gt() {
                    return Err("min_turns_to_alert must be 0: a per-conversation floor can't be expressed as a condition; send 0, or \
write a condition monitor that filters the conversations it reads"
                        .to_string());
                }
            }
            check_aggregation(params, &["max", "avg", "p99", "p95", "p90", "p50"], "max")
        }
        "deprecated_model_usage" => Ok(()),
        "llm_error_rate" => check_optional_text(params, "provider", 100),
        "llm_latency" => {
            check_aggregation(params, &["max", "avg", "p99", "p95", "p90", "p50"], "p95")?;
            check_optional_text(params, "provider", 100)
        }
        "token_usage" => {
            let dimension =
                param(params, "dimension").map_or_else(|| "output".to_string(), Json::py_str);
            let dimensions = ["cache_creation", "cache_read", "input", "output"];
            if !dimensions.contains(&dimension.as_str()) {
                return Err(format!(
                    "dimension must be one of {}; got {}",
                    listed(&dimensions),
                    str_repr(&dimension)
                ));
            }
            check_aggregation(
                params,
                &["sum", "max", "avg", "p99", "p95", "p90", "p50"],
                "sum",
            )?;
            check_optional_text(params, "model", 200)
        }
        "tool_error_rate" => {
            check_optional_text(params, "tool_name", 200)?;
            let Some(excluded) =
                param(params, "excluded_error_types").filter(|v| !matches!(v, Json::Null))
            else {
                return Ok(());
            };
            let Json::Array(entries) = excluded else {
                return Err("excluded_error_types, when set, must be a list of strings".to_string());
            };
            if entries.len() > 50 {
                return Err("excluded_error_types must have at most 50 entries".to_string());
            }
            for entry in entries {
                let ok = matches!(entry, Json::Str(s) if !strip(s).is_empty());
                if !ok {
                    return Err(
                        "excluded_error_types entries must be non-empty strings".to_string()
                    );
                }
                if let Json::Str(s) = entry {
                    if s.chars().count() > 200 {
                        return Err(
                            "excluded_error_types entries must be at most 200 characters"
                                .to_string(),
                        );
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `repr(sorted(names))`.
fn listed(names: &[&str]) -> String {
    let mut sorted: Vec<&str> = names.to_vec();
    sorted.sort_unstable();
    format!(
        "[{}]",
        sorted
            .iter()
            .map(|n| str_repr(n))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `_check_aggregation` / `_check_params`' aggregation: `str(params.get("aggregation", default))` in the list.
fn check_aggregation(params: &Params, allowed: &[&str], default: &str) -> Result<(), String> {
    let agg = param(params, "aggregation").map_or_else(|| default.to_string(), Json::py_str);
    if allowed.contains(&agg.as_str()) {
        Ok(())
    } else {
        Err(format!(
            "aggregation must be one of {}; got {}",
            listed(allowed),
            str_repr(&agg)
        ))
    }
}

/// A param that, when set, must be non-empty text of at most `max` characters (`provider`, `model`, `tool_name`).
fn check_optional_text(params: &Params, name: &str, max: usize) -> Result<(), String> {
    match param(params, name) {
        None | Some(Json::Null) => Ok(()),
        Some(Json::Str(s)) if !strip(s).is_empty() => {
            if s.chars().count() > max {
                Err(format!("{name} must be at most {max} characters"))
            } else {
                Ok(())
            }
        }
        Some(_) => Err(format!("{name}, when set, must be a non-empty string")),
    }
}

/// `_base._require_int` for a param that is present: `int(value)` as decimal text, exactly (a
/// float truncated, text read as Python's `int()` reads it).
fn require_int(v: &Json, key: &str, minimum: i128) -> Result<String, String> {
    let not_int =
        |type_name: &str| format!("param {} must be an int (got {type_name})", str_repr(key));
    let n = match v {
        Json::Bool(_) => return Err(not_int("bool")),
        Json::Int(i) => i.to_string(),
        // An infinity is Python's OverflowError out of the check, not this error; the JSON reader
        // reads one only from a literal past the largest double.
        Json::Float(f) if f.is_finite() => crate::pyfmt::float_int_text(*f),
        Json::Str(s) => crate::pyfmt::int_text(s).map_err(|_| not_int("str"))?,
        Json::Null => return Err(not_int("NoneType")),
        Json::Float(_) => return Err(not_int("float")),
        Json::Array(_) => return Err(not_int("list")),
        Json::Object(_) => return Err(not_int("dict")),
    };
    if int_text_cmp(&n, minimum).is_lt() {
        return Err(format!(
            "param {} must be >= {minimum} (got {n})",
            str_repr(key)
        ));
    }
    Ok(n)
}

/// An integer's decimal text against a number: past 128 bits, its sign decides.
fn int_text_cmp(text: &str, other: i128) -> std::cmp::Ordering {
    match text.parse::<i128>() {
        Ok(n) => n.cmp(&other),
        Err(_) if text.starts_with('-') => std::cmp::Ordering::Less,
        Err(_) => std::cmp::Ordering::Greater,
    }
}

// --------------------------------------------------------------------------- builds

fn cmp(key: &str, op: &str, value: &str) -> FilterNode {
    FilterNode::Cmp {
        key: key.to_string(),
        op: op.to_string(),
        value: Value::Str(value.to_string()),
        negated: false,
    }
}

fn one_of(key: &str, values: &[String], negated: bool) -> FilterNode {
    FilterNode::In {
        key: key.to_string(),
        values: values.iter().map(|v| Value::Str(v.clone())).collect(),
        negated,
    }
}

/// `monitor_presets._filter`.
fn filter_text(nodes: &[FilterNode]) -> String {
    nodes
        .iter()
        .map(print_filter)
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// `monitor_presets._query`.
fn query(
    name: &str,
    nodes: &[FilterNode],
    aggregation: &str,
    keys: &[String],
    extra: Vec<(&str, Json)>,
) -> Json {
    let mut items: Vec<(&str, Json)> = vec![
        ("name", Json::Str(name.into())),
        ("signal", Json::Str("traces".into())),
        ("filter", Json::Str(filter_text(nodes))),
        ("aggregation", Json::Str(aggregation.into())),
    ];
    if !keys.is_empty() {
        items.push((
            "groupBy",
            Json::Array(keys.iter().map(|k| Json::Str(k.clone())).collect()),
        ));
    }
    items.extend(extra);
    object(items)
}

/// `monitor_presets._scope`: grouped, spans without the attribute are dropped; else the one value, when set.
fn scope(attribute: &str, value: Option<&Json>, keys: &[String]) -> Vec<FilterNode> {
    if !keys.is_empty() {
        return vec![cmp(attribute, "!=", "")];
    }
    match value {
        Some(Json::Str(s)) if !strip(s).is_empty() => vec![cmp(attribute, "=", strip(s))],
        _ => Vec::new(),
    }
}

fn formula(name: &str, expression: &str) -> Json {
    object(vec![
        ("name", Json::Str(name.into())),
        ("expression", Json::Str(expression.into())),
        ("unit", Json::Str("1".into())),
    ])
}

/// Each preset's build: (queries, formulas, the name `detect` compares).
fn build(
    preset_id: &str,
    params: &Params,
    keys: &[String],
) -> Result<(Vec<Json>, Vec<Json>, &'static str), ConditionSourceError> {
    let chat = cmp("gen_ai.operation.name", "=", "chat");
    Ok(match preset_id {
        "llm_error_rate" => {
            let mut base = vec![chat];
            base.extend(scope(
                "gen_ai.provider.name",
                param(params, "provider"),
                keys,
            ));
            let mut errors = base.clone();
            errors.push(cmp("status", "=", "error"));
            (
                vec![
                    query("errors", &errors, "count()", keys, vec![]),
                    query("calls", &base, "count()", keys, vec![]),
                ],
                vec![formula("error_rate", "errors / calls")],
                "error_rate",
            )
        }
        "llm_latency" => {
            let mut base = vec![chat];
            base.extend(scope(
                "gen_ai.provider.name",
                param(params, "provider"),
                keys,
            ));
            let aggregation = choice(params, "aggregation", "p95");
            (
                vec![query(
                    "latency",
                    &base,
                    &format!("{aggregation}(duration)"),
                    keys,
                    vec![],
                )],
                vec![],
                "latency",
            )
        }
        "token_usage" => {
            let mut base = vec![chat];
            base.extend(scope("gen_ai.request.model", param(params, "model"), keys));
            let attribute = match choice(params, "dimension", "output").as_str() {
                "input" => "gen_ai.usage.input_tokens",
                "output" => "gen_ai.usage.output_tokens",
                "cache_read" => "gen_ai.usage.cache_read.input_tokens",
                "cache_creation" => "gen_ai.usage.cache_creation.input_tokens",
                other => {
                    return Err(ConditionSourceError::new(vec![format!(
                        "params: unknown token dimension {}",
                        str_repr(other)
                    )]))
                }
            };
            let aggregation = choice(params, "aggregation", "sum");
            (
                vec![query(
                    "tokens",
                    &base,
                    &format!("{aggregation}({attribute})"),
                    keys,
                    vec![],
                )],
                vec![],
                "tokens",
            )
        }
        "tool_error_rate" => {
            let mut base = vec![cmp("gen_ai.operation.name", "=", "execute_tool")];
            base.extend(scope("gen_ai.tool.name", param(params, "tool_name"), keys));
            let mut unexpected = vec![
                cmp("status", "=", "error"),
                cmp("error.type", "!=", "tool_error"),
            ];
            let excluded: Vec<String> = match param(params, "excluded_error_types") {
                Some(Json::Array(items)) => items
                    .iter()
                    .map(|v| strip(&v.py_str()).to_string())
                    .collect(),
                _ => Vec::new(),
            };
            if !excluded.is_empty() {
                unexpected.push(one_of("error.type", &excluded, true));
            }
            let mut errors = base.clone();
            errors.extend(unexpected);
            (
                vec![
                    query("errors", &errors, "count()", keys, vec![]),
                    query("calls", &base, "count()", keys, vec![]),
                ],
                vec![formula("tool_error_rate", "errors / calls")],
                "tool_error_rate",
            )
        }
        "deprecated_model_usage" => {
            let operations: Vec<String> = INFERENCE_OPERATIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            let nodes = vec![
                one_of("gen_ai.operation.name", &operations, false),
                FilterNode::InCatalog {
                    key: "gen_ai.request.model".into(),
                    name: "deprecated_models".into(),
                    negated: false,
                },
            ];
            (
                vec![query("usage", &nodes, "count()", keys, vec![])],
                vec![],
                "usage",
            )
        }
        "conversation_turns" => {
            let base = vec![chat, cmp("gen_ai.conversation.id", "!=", "")];
            if !keys.is_empty() {
                (
                    vec![query("turns", &base, "count()", keys, vec![])],
                    vec![],
                    "turns",
                )
            } else {
                let reduce = choice(params, "aggregation", "max");
                let per_conversation = object(vec![
                    (
                        "by",
                        Json::Array(vec![Json::Str("gen_ai.conversation.id".into())]),
                    ),
                    ("aggregation", Json::Str("count()".into())),
                ]);
                (
                    vec![query(
                        "turns",
                        &base,
                        &format!("{reduce}()"),
                        keys,
                        vec![("perEntity", per_conversation)],
                    )],
                    vec![],
                    "turns",
                )
            }
        }
        "observation_health" => {
            // `params[name].strip()`, of the text `expand_preset` already required.
            let text = |name: &str| match param(params, name) {
                Some(Json::Str(s)) if !strip(s).is_empty() => Ok(strip(s).to_string()),
                _ => Err(refuse(
                    &format!("params.{name}"),
                    &format!("{name} is required"),
                    "choose the service and environment to monitor",
                )),
            };
            let mut reasons: Vec<String> = OBSERVATION_FAILURE_REASONS
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            reasons.push("recovered".into());
            let mut nodes = vec![
                cmp("log.event_name", "=", "struct.observations.health"),
                cmp("service.name", "=", &text("service_name")?),
                cmp(
                    "resource.deployment.environment.name",
                    "=",
                    &text("environment")?,
                ),
                one_of("struct.observations.reason", &reasons, false),
            ];
            nodes.extend(OBSERVATION_HEALTH_KEYS.iter().map(|k| cmp(k, "!=", "")));
            let mut q = query(
                "health",
                &nodes,
                "max_by(severity_number, struct.observations.process_sequence)",
                keys,
                vec![],
            );
            if let Json::Object(items) = &mut q {
                for (k, v) in items.iter_mut() {
                    if k == "signal" {
                        *v = Json::Str("logs".into());
                    }
                }
            }
            (vec![q], vec![], "health")
        }
        other => {
            return Err(refuse(
                "presetId",
                &format!("unknown preset {}", str_repr(other)),
                "use one of the presets",
            ))
        }
    })
}

/// `monitor_presets._duration`: whole days, hours or minutes, else seconds.
fn duration_text(seconds: i64) -> String {
    for (unit, size) in [("d", 86_400), ("h", 3600), ("m", 60)] {
        if seconds.rem_euclid(size) == 0 {
            return format!("{}{unit}", seconds.div_euclid(size));
        }
    }
    format!("{seconds}s")
}

/// What a preset expands to: the document a monitor stores (before admission dumps it), the monitor
/// it reads as, and the preset it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct ExpandedPreset {
    pub document: Json,
    pub source: ConditionSource,
}

fn escape_braces(text: &str, limit: usize) -> String {
    crate::presentation::escape_literal(text, limit)
}

fn take_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn scoped_param(params: &Params, name: &str) -> Option<String> {
    match param(params, name) {
        Some(Json::Str(s)) => {
            let trimmed = strip(s);
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

fn preset_presentation(preset_id: &str, params: &Params, keys: &[String]) -> Json {
    use crate::presentation::{HEADLINE_MAX, SUBJECT_MAX};

    let grouped = !keys.is_empty();
    match preset_id {
        "observation_health" => object(vec![
            (
                "headline",
                Json::Str("A configured Observation cannot install or run".into()),
            ),
            ("groupNoun", Json::Str("Observation condition".into())),
            ("subject", Json::Str("Observation health".into())),
        ]),
        "llm_error_rate" => {
            if grouped {
                object(vec![
                    (
                        "headline",
                        Json::Str(
                            "{value} of {group.gen_ai.provider.name} LLM calls failed".into(),
                        ),
                    ),
                    ("detail", Json::Str("{errors} of {calls} calls".into())),
                    ("groupNoun", Json::Str("provider".into())),
                    ("subject", Json::Str("LLM calls".into())),
                ])
            } else {
                let who = match scoped_param(params, "provider") {
                    Some(scope) => format!("{scope} LLM calls"),
                    None => "LLM calls".into(),
                };
                let prefix = "{value} of ";
                let suffix = " failed";
                let headline = format!(
                    "{prefix}{}{suffix}",
                    escape_braces(
                        &who,
                        HEADLINE_MAX.saturating_sub(prefix.len() + suffix.len())
                    )
                );
                object(vec![
                    ("headline", Json::Str(headline)),
                    ("detail", Json::Str("{errors} of {calls} calls".into())),
                    ("subject", Json::Str(take_chars(&who, SUBJECT_MAX))),
                ])
            }
        }
        "llm_latency" => {
            let agg = choice(params, "aggregation", "p95");
            let how = match agg.as_str() {
                "avg" => "on average".to_string(),
                "max" => "at most".to_string(),
                "min" => "at least".to_string(),
                other => format!("at {other}"),
            };
            if grouped {
                object(vec![
                    (
                        "headline",
                        Json::Str(format!(
                            "{{group.gen_ai.provider.name}} LLM calls took {{value}} {how}"
                        )),
                    ),
                    ("groupNoun", Json::Str("provider".into())),
                    ("subject", Json::Str("LLM calls".into())),
                ])
            } else {
                let who = match scoped_param(params, "provider") {
                    Some(scope) => format!("{scope} LLM calls"),
                    None => "LLM calls".into(),
                };
                let suffix = format!(" took {{value}} {how}");
                let headline = format!(
                    "{}{suffix}",
                    escape_braces(&who, HEADLINE_MAX.saturating_sub(suffix.chars().count()))
                );
                object(vec![
                    ("headline", Json::Str(headline)),
                    ("subject", Json::Str(take_chars(&who, SUBJECT_MAX))),
                ])
            }
        }
        "token_usage" => {
            let dim = choice(params, "dimension", "output").replace('_', " ");
            let agg = choice(params, "aggregation", "sum");
            if grouped {
                object(vec![
                    (
                        "headline",
                        Json::Str(format!(
                            "{{group.gen_ai.request.model}} {dim} tokens ({agg}) reached {{value}}"
                        )),
                    ),
                    ("groupNoun", Json::Str("model".into())),
                    ("subject", Json::Str(format!("{dim} tokens"))),
                ])
            } else {
                let who = match scoped_param(params, "model") {
                    Some(scope) => format!("{scope} {dim} tokens"),
                    None => format!("LLM {dim} tokens"),
                };
                let suffix = format!(" ({agg}) reached {{value}}");
                let headline = format!(
                    "{}{suffix}",
                    escape_braces(&who, HEADLINE_MAX.saturating_sub(suffix.chars().count()))
                );
                object(vec![
                    ("headline", Json::Str(headline)),
                    ("subject", Json::Str(take_chars(&who, SUBJECT_MAX))),
                ])
            }
        }
        "tool_error_rate" => {
            if grouped {
                object(vec![
                    (
                        "headline",
                        Json::Str("{value} of {group.gen_ai.tool.name} tool calls failed".into()),
                    ),
                    ("detail", Json::Str("{errors} of {calls} calls".into())),
                    ("groupNoun", Json::Str("tool".into())),
                    ("subject", Json::Str("tool calls".into())),
                ])
            } else {
                let who = match scoped_param(params, "tool_name") {
                    Some(scope) => format!("{scope} tool calls"),
                    None => "Tool calls".into(),
                };
                let prefix = "{value} of ";
                let suffix = " failed";
                let headline = format!(
                    "{prefix}{}{suffix}",
                    escape_braces(
                        &who,
                        HEADLINE_MAX.saturating_sub(prefix.len() + suffix.len())
                    )
                );
                object(vec![
                    ("headline", Json::Str(headline)),
                    ("detail", Json::Str("{errors} of {calls} calls".into())),
                    ("subject", Json::Str(take_chars(&who, SUBJECT_MAX))),
                ])
            }
        }
        "deprecated_model_usage" => {
            if grouped {
                object(vec![
                    (
                        "headline",
                        Json::Str(
                            "Deprecated model {group.gen_ai.request.model} was called {value} times".into(),
                        ),
                    ),
                    ("groupNoun", Json::Str("model".into())),
                    ("subject", Json::Str("deprecated models".into())),
                ])
            } else {
                object(vec![
                    (
                        "headline",
                        Json::Str("Deprecated models were called {value} times".into()),
                    ),
                    ("subject", Json::Str("deprecated models".into())),
                ])
            }
        }
        "conversation_turns" => {
            if grouped {
                object(vec![
                    (
                        "headline",
                        Json::Str(
                            "Conversation {group.gen_ai.conversation.id} reached {value} turns"
                                .into(),
                        ),
                    ),
                    ("groupNoun", Json::Str("conversation".into())),
                    ("subject", Json::Str("conversations".into())),
                ])
            } else {
                let reduce = choice(params, "aggregation", "max");
                object(vec![
                    (
                        "headline",
                        Json::Str(format!("Conversation turns ({reduce}) reached {{value}}")),
                    ),
                    ("subject", Json::Str("conversations".into())),
                ])
            }
        }
        _ => object(vec![(
            "headline",
            Json::Str("Monitored value reached {value}".into()),
        )]),
    }
}

/// `monitor_presets.expand_preset`: the condition a monitor created from this preset stores.
pub fn expand_preset(
    preset_id: &str,
    params: &Params,
    comparator: &str,
    value: f64,
    evaluation_window_seconds: i64,
    cadence_seconds: i64,
    group_by_keys: &[String],
) -> Result<ExpandedPreset, ConditionSourceError> {
    let Some(p) = preset(preset_id) else {
        let mut ids: Vec<&str> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        return Err(refuse(
            "presetId",
            &format!("unknown preset {}", str_repr(preset_id)),
            &format!("use one of: {}", ids.join(", ")),
        ));
    };
    if preset_id == "observation_health" {
        for name in ["service_name", "environment"] {
            let ok = matches!(param(params, name), Some(Json::Str(s)) if !strip(s).is_empty());
            if !ok {
                return Err(refuse(
                    &format!("params.{name}"),
                    &format!("{name} is required"),
                    "choose the service and environment to monitor",
                ));
            }
        }
        if params
            .iter()
            .any(|(k, _)| !matches!(k, Json::Str(t) if t == "service_name" || t == "environment"))
        {
            return Err(refuse(
                "params",
                "unknown Observation-health parameter",
                "send only service_name and environment",
            ));
        }
        if comparator != "gt" || value != 9.0 {
            return Err(refuse(
                "threshold",
                "Observation health compares the latest severity with INFO",
                "send gt with value 9",
            ));
        }
    } else if let Err(problem) = validate_params(preset_id, params) {
        return Err(refuse(
            "params",
            &problem,
            &format!("send the parameters {preset_id} takes"),
        ));
    }
    let mut keys: Vec<String> = group_by_keys.to_vec();
    if preset_id == "observation_health" {
        let health: Vec<String> = OBSERVATION_HEALTH_KEYS
            .iter()
            .map(|k| (*k).to_string())
            .collect();
        if !keys.is_empty() && keys != health {
            return Err(refuse(
                "groupByKeys",
                "Observation health needs each SDK stream and condition",
                "omit groupByKeys to use the required identity",
            ));
        }
        keys = health;
    } else if let Some(axis) = p.axis {
        if !keys.is_empty() && keys != [axis.to_string()] {
            return Err(refuse(
                "groupByKeys",
                &format!("{preset_id} groups only by {axis}"),
                &format!("send [] or [\"{axis}\"]"),
            ));
        }
    }
    let Some(cadence) = cadence_name(cadence_seconds) else {
        return Err(refuse(
            "cadenceSeconds",
            &format!("{cadence_seconds} isn't a condition cadence"),
            "use 60, 300, 900, 3600, 7200 or 21600",
        ));
    };
    let (queries, formulas, on) = build(preset_id, params, &keys)?;
    // `_COMPARATOR_TO_OP[comparator]`, after the build, as Python looks it up.
    let Some(op) = comparator_op(comparator) else {
        return Err(ConditionSourceError::raised(
            "KeyError",
            str_repr(comparator),
        ));
    };
    let mut items: Vec<(&str, Json)> = vec![
        ("version", Json::Str("struct-condition/1".into())),
        ("kind", Json::Str("monitor".into())),
        ("queries", Json::Array(queries)),
        (
            "window",
            Json::Str(duration_text(evaluation_window_seconds)),
        ),
        ("cadence", Json::Str(cadence.into())),
        (
            "detect",
            object(vec![
                ("kind", Json::Str("threshold".into())),
                ("on", Json::Str(on.into())),
                ("op", Json::Str(op.into())),
                ("value", Json::Float(value)),
            ]),
        ),
    ];
    if !formulas.is_empty() {
        items.push(("formulas", Json::Array(formulas)));
    }
    items.push((
        "presentation",
        preset_presentation(preset_id, params, &keys),
    ));
    let document = object(items);
    // admit_condition: decode (validate_condition), then the monitor fields' window bounds.
    let monitor = Monitor::from_json(&document)
        .map_err(|e| ConditionSourceError::new(vec![e.to_string()]))?;
    window_bounds(&monitor)?;
    Ok(ExpandedPreset {
        document,
        source: ConditionSource {
            document: monitor,
            preset: Some(PresetRef {
                id: p.id.to_string(),
                version: i128::from(p.version),
            }),
        },
    })
}

/// `monitor_conditions._window_seconds`' bounds: the longest window any query reads, 1m to 30d.
fn window_bounds(monitor: &Monitor) -> Result<(), ConditionSourceError> {
    let longest = monitor
        .queries
        .iter()
        .filter_map(|q| q.window.as_ref().or(monitor.window.as_ref()))
        .map(|w| w.seconds())
        .max();
    let Some(longest) = longest else {
        return Err(refuse(
            "window",
            "no window",
            "set \"window\" (e.g. \"15m\"), or a window on every query",
        ));
    };
    if longest < MIN_WINDOW_SECONDS {
        return Err(refuse(
            "window",
            &format!("a window of {longest}s is shorter than a monitor's 1m minimum"),
            "use \"1m\" or longer",
        ));
    }
    if longest > MAX_WINDOW_SECONDS {
        return Err(refuse(
            "window",
            &format!("a window of {longest}s is longer than a monitor's 30d maximum"),
            "use \"30d\" or shorter",
        ));
    }
    Ok(())
}

/// A template monitor's stored form (`MonitorEntity`'s columns that `template_condition` reads).
#[derive(Clone, Copy, Debug)]
pub struct TemplateForm<'a> {
    /// `source_config`: `{"template_id" (or the older "templateId"), "params"}`.
    pub source_config: &'a Json,
    /// `threshold`: `{"comparator", "value"}`.
    pub threshold: &'a Json,
    pub evaluation_window_seconds: Option<i64>,
    pub cadence_seconds: Option<i64>,
    pub group_by_keys: &'a [String],
}

const NO_CONDITION_FIX: &str = "write a condition monitor instead (sourceType \"condition\"; GET /api/monitors/presets lists the forms \
POST /api/monitors/presets/expand turns into one)";

/// `monitor_presets.template_condition`: a template monitor's form as its preset's condition, what
/// every check of a template monitor runs. Its checks in Python's order, each value converted as
/// Python converts it (`dict()` of the source config and of the parameters, `float()` of the
/// threshold's value), so no form reads as a wider or narrower condition than Python's; what
/// Python raises other than `ConditionSourceError` is marked `raised`.
pub fn template_condition(form: TemplateForm) -> Result<ExpandedPreset, ConditionSourceError> {
    // canonical_source_config(dict(source_config or {})): an explicit template_id wins over the
    // older templateId.
    let config = py_dict(form.source_config)?;
    let template_id = param(&config, "template_id")
        .or_else(|| param(&config, "templateId"))
        .filter(|v| v.truthy())
        .map_or_else(String::new, Json::py_str);
    if !preset(&template_id).is_some_and(|p| !p.has_form) {
        let shown = if template_id.is_empty() {
            "unnamed"
        } else {
            template_id.as_str()
        };
        return Err(refuse(
            "sourceConfig.template_id",
            &format!("the {shown} template has no condition form, and monitors read telemetry only through conditions"),
            NO_CONDITION_FIX,
        ));
    }
    // A threshold that isn't an object reads as {}, as in Python.
    let limit: &[(String, Json)] = form.threshold.as_object().unwrap_or(&[]);
    let comparator = member(limit, "comparator");
    if let Some(unhashable @ (Json::Array(_) | Json::Object(_))) = comparator {
        // `comparator not in _COMPARATOR_TO_OP` can't look a list or an object up.
        return Err(ConditionSourceError::raised(
            "TypeError",
            format!("unhashable type: '{}'", unhashable.py_type()),
        ));
    }
    let value = member(limit, "value").filter(|v| !matches!(v, Json::Null));
    let (comparator, value) = match (comparator, value) {
        (Some(Json::Str(c)), Some(value)) if comparator_op(c).is_some() => (c.clone(), value),
        _ => {
            return Err(refuse(
                "threshold",
                "a template monitor needs a threshold",
                "send comparator and value",
            ))
        }
    };
    let (Some(window), Some(cadence)) = (
        form.evaluation_window_seconds.filter(|w| *w != 0),
        form.cadence_seconds.filter(|c| *c != 0),
    ) else {
        return Err(refuse(
            "evaluationWindowSeconds",
            "a template monitor needs a window and a cadence",
            "send both",
        ));
    };
    // expand_preset(params=dict(config.get("params") or {}), value=float(limit["value"]), ...):
    // the parameters, then the value.
    let params = py_dict(param(&config, "params").unwrap_or(&Json::Null))?;
    let value = py_float(value)?;
    expand_preset(
        &template_id,
        &params,
        &comparator,
        value,
        window,
        cadence,
        form.group_by_keys,
    )
}

/// The monitor row's columns `monitor_condition_source` reads.
#[derive(Clone, Copy, Debug)]
pub struct MonitorRow<'a> {
    /// `"template"`, `"condition"`, or another source type.
    pub source_type: &'a str,
    pub source_config: &'a Json,
    pub threshold: &'a Json,
    pub evaluation_window_seconds: Option<i64>,
    pub cadence_seconds: Option<i64>,
    pub group_by_keys: &'a [String],
}

/// `monitor_presets.monitor_condition_source`: the condition a monitor's check runs, its own or a
/// template's preset.
pub fn monitor_condition_source(
    monitor: MonitorRow,
) -> Result<ConditionSource, ConditionSourceError> {
    if monitor.source_type == "template" {
        let form = TemplateForm {
            source_config: monitor.source_config,
            threshold: monitor.threshold,
            evaluation_window_seconds: monitor.evaluation_window_seconds,
            cadence_seconds: monitor.cadence_seconds,
            group_by_keys: monitor.group_by_keys,
        };
        return template_condition(form).map(|expanded| expanded.source);
    }
    crate::monitor_conditions::decode_condition_source(monitor.source_config)
}
