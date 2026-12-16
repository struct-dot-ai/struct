//! What a monitor's write checks and derives before it is saved, and what its reads derive, as the
//! hosted API does it, on Struct QL (`struct-ql`), the language the evaluator runs:
//!
//! - [`admit_condition`]: a condition source decoded with every check of the language, refused when
//!   the evaluator could not run it, and the fields a monitor takes from it (window, cadence, group
//!   keys and a read-only copy of the threshold), with the canonical document it is stored as;
//! - [`check_condition_fields`] and [`threshold_problem`]: a window, cadence, group keys or threshold
//!   sent beside a condition must be the ones it decides;
//! - [`template_condition`] and [`expand_preset`]: a template monitor's form, and a preset's form,
//!   as the condition they run; [`unoffered_template`] and [`unoffered_preset`]: the refusal of a
//!   template or preset the server's catalog doesn't list ([`crate::MonitorCatalog`]), before either
//!   is expanded;
//! - [`card_summary`]: the plain-language line every read shows;
//! - [`validate_group_by_keys`], [`validate_monitor_labels`], [`canonical_source_config`],
//!   [`resolve_no_data_behavior`] and [`anomaly_band_state`];
//! - [`presented`]: an admission's refusal lines in the words of the server's catalog and named
//!   sets.
//!
//! Each refusal includes one repair hint per line in the form `path: problem; fix`.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};
use struct_alerts::preview;
use struct_alerts::seams::no_metric_display;
use struct_monitors::named_sets::NamedSetTimeline;
use struct_ql::contract::{Comparator, Detect, Leaf, Monitor, Query};
use struct_ql::errors::{Fail, Refusal};
use struct_ql::json::Json;
use struct_ql::monitor_conditions::{
    check_each_new_row, decode_condition_source, issue, refuse_several_anomalies, ConditionSource,
};
use struct_ql::monitor_presets::{self, TemplateForm};
use struct_ql::parse::{formula_refs, parse_formula};
use struct_ql::pyfmt::{float_repr, format_g, parse_float, str_repr};
use struct_ql::{Parser, TextParser};

use crate::store::telemetry::named_sets;
use crate::MonitorCatalog;

/// A condition's cadences, by the document's spelling.
const CONDITION_CADENCE_SECONDS: [(&str, i64); 6] = [
    ("1m", 60),
    ("5m", 300),
    ("15m", 900),
    ("1h", 3600),
    ("2h", 7200),
    ("6h", 21600),
];
/// A monitor's window bounds.
const MIN_WINDOW_SECONDS: i64 = 60;
const MAX_WINDOW_SECONDS: i64 = 30 * 86_400;
/// Group keys a monitor may have, and how long each may be.
const MAX_GROUP_BY_KEYS: usize = 4;
const MAX_GROUP_BY_KEY_LENGTH: usize = 128;
const MAX_LABELS: usize = 32;
const MAX_LABEL_KEY_LENGTH: usize = 64;
const MAX_LABEL_VALUE_LENGTH: usize = 256;
/// Label keys the dispatcher writes into every alert, so a monitor can't set them or group by them.
/// The hosted API also reserves the two that name its accounts, which one installation never
/// writes.
const RESERVED_LABEL_KEYS: [&str; 5] = [
    "monitor_id",
    "monitor_name",
    "severity",
    "alertname",
    "state",
];
/// How old a monitor's oldest anomaly band may be before its bands read as stale.
const BANDS_STALE_AFTER_HOURS: i64 = 48;

/// What an admitted condition decides, and the source it is stored as.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AdmittedCondition {
    /// `{"condition": <the canonical document>, "preset": {"id", "version"} | null}`.
    pub source_config: Value,
    pub evaluation_window_seconds: i64,
    pub cadence_seconds: i64,
    pub group_by_keys: Vec<String>,
    /// `{"comparator", "value"}` of the detect's first comparison, `value` a float; `None` when
    /// it compares nothing (an anomaly).
    pub threshold: Option<Value>,
}

/// One parser for every admission, as the evaluator shares one across checks.
fn parser() -> &'static Arc<dyn Parser> {
    static PARSER: OnceLock<Arc<dyn Parser>> = OnceLock::new();
    PARSER.get_or_init(TextParser::shared)
}

// ── JSON between the API and the language ──

/// A request's JSON as the language reads it: ints apart from floats, keys as they came.
fn to_ql(value: &Value) -> Json {
    Json::parse(&value.to_string()).unwrap_or(Json::Null)
}

/// A threshold for the language: a value the body read as NaN or an infinity (kept as Python's
/// `repr` of it, since JSON has none) becomes that float again.
fn threshold_ql(threshold: &Value) -> Json {
    let mut limit = to_ql(threshold);
    let non_finite = match threshold.get("value").and_then(Value::as_str) {
        Some("nan") => Some(f64::NAN),
        Some("inf") => Some(f64::INFINITY),
        Some("-inf") => Some(f64::NEG_INFINITY),
        _ => None,
    };
    if let (Json::Object(items), Some(number)) = (&mut limit, non_finite) {
        for (key, value) in items.iter_mut() {
            if key == "value" {
                *value = Json::Float(number);
            }
        }
    }
    limit
}

/// The language's JSON as the API stores and answers it.
fn from_ql(value: &Json) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// Python's `type(value).__name__` of a JSON value.
fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python's `str()` of a JSON value read from a request.
fn py_str(value: Option<&Value>) -> String {
    match value {
        None => "None".into(),
        Some(value) => to_ql(value).py_str(),
    }
}

/// Python's `float()` of a JSON value: `None` where Python raises.
fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(text) => parse_float(text),
        _ => None,
    }
}

/// A list of strings as Python writes it: `['a', 'b']`.
fn py_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| str_repr(item)).collect();
    format!("[{}]", quoted.join(", "))
}

/// Python's truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Bool(true) => true,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

// ── Group keys and labels ──

/// `re.match(r"^...$")`: `$` also matches before one trailing newline.
fn without_final_newline(text: &str) -> &str {
    text.strip_suffix('\n').unwrap_or(text)
}

/// `[a-zA-Z][a-zA-Z0-9_]*`, whole.
fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Identifier segments separated by dots, whole.
fn is_attribute_key(text: &str) -> bool {
    text.split('.').all(is_identifier)
}

/// `monitor_utils.validate_group_by_keys`: the keys, or why they can't group a monitor.
pub(crate) fn validate_group_by_keys(value: &Value) -> Result<Vec<String>, String> {
    let items = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => return Err("groupByKeys must be a JSON array of strings".into()),
    };
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if items.len() > MAX_GROUP_BY_KEYS {
        return Err(format!(
            "groupByKeys: at most {MAX_GROUP_BY_KEYS} keys allowed (got {}).",
            items.len()
        ));
    }
    let mut keys = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::String(key) = item else {
            return Err(format!(
                "groupByKeys[{index}] must be a string (got {})",
                py_type(item)
            ));
        };
        let length = key.chars().count();
        if length == 0 {
            return Err(format!("groupByKeys[{index}] must be non-empty"));
        }
        if length > MAX_GROUP_BY_KEY_LENGTH {
            return Err(format!(
                "groupByKeys[{index}] length must be <= {MAX_GROUP_BY_KEY_LENGTH} (got {length})"
            ));
        }
        if RESERVED_LABEL_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "groupByKeys[{index}]={} is reserved (auto-injected by the dispatcher); pick a \
                 different attribute key",
                str_repr(key)
            ));
        }
        if !is_attribute_key(without_final_newline(key)) {
            return Err(format!(
                "groupByKeys[{index}]={} is not a valid OTel attribute key (expected identifier \
                 segments separated by dots, e.g. 'gen_ai.tool.name')",
                str_repr(key)
            ));
        }
        keys.push(key.clone());
    }
    let mut distinct = keys.clone();
    distinct.sort();
    distinct.dedup();
    if distinct.len() != keys.len() {
        return Err("groupByKeys must not contain duplicate keys".into());
    }
    Ok(keys)
}

/// `monitor_utils.validate_monitor_labels`: why a monitor's labels can't be saved.
pub(crate) fn validate_monitor_labels(value: &Value) -> Result<(), String> {
    let labels = match value {
        Value::Null => return Ok(()),
        Value::Object(labels) => labels,
        _ => return Err("labels must be a JSON object".into()),
    };
    if labels.len() > MAX_LABELS {
        return Err(format!(
            "labels: at most {MAX_LABELS} entries allowed (got {})",
            labels.len()
        ));
    }
    for (key, value) in labels {
        if RESERVED_LABEL_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "label key '{key}' is reserved and auto-injected by the dispatcher"
            ));
        }
        if !is_identifier(without_final_newline(key)) {
            return Err(format!(
                "label key '{key}' must match [a-zA-Z][a-zA-Z0-9_]*"
            ));
        }
        if key.chars().count() > MAX_LABEL_KEY_LENGTH {
            let start: String = key.chars().take(20).collect();
            return Err(format!(
                "label key '{start}...' length must be <= {MAX_LABEL_KEY_LENGTH}"
            ));
        }
        let Value::String(text) = value else {
            return Err(format!(
                "label '{key}' value must be a string (got {})",
                py_type(value)
            ));
        };
        let length = text.chars().count();
        if length < 1 {
            return Err(format!("label '{key}' value must be non-empty"));
        }
        if length > MAX_LABEL_VALUE_LENGTH {
            return Err(format!(
                "label '{key}' value length must be <= {MAX_LABEL_VALUE_LENGTH}"
            ));
        }
        if text.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
            return Err(format!(
                "label '{key}' value contains disallowed control characters"
            ));
        }
    }
    Ok(())
}

/// `monitor_utils.canonical_source_config`: a template's id under `template_id`; an explicit
/// `template_id` wins over `templateId`.
pub(crate) fn canonical_source_config(config: &Value) -> Value {
    let Value::Object(object) = config else {
        return config.clone();
    };
    let Some(template_id) = object.get("templateId") else {
        return config.clone();
    };
    let mut canonical: Map<String, Value> = object
        .iter()
        .filter(|(key, _)| key.as_str() != "templateId")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    canonical
        .entry("template_id")
        .or_insert_with(|| template_id.clone());
    Value::Object(canonical)
}

// ── Admission ──

fn source_error(path: &str, message: &str, fix: &str) -> Vec<String> {
    vec![issue(path, message, fix)]
}

/// `monitor_conditions._leaves`.
fn leaves(doc: &Monitor) -> Vec<Leaf> {
    match &doc.detect {
        Detect::Compound(compound) => compound.conditions.clone(),
        Detect::Threshold(leaf) => vec![Leaf::Threshold(leaf.clone())],
        Detect::Anomaly(leaf) => vec![Leaf::Anomaly(leaf.clone())],
        Detect::Forecast(leaf) => vec![Leaf::Forecast(leaf.clone())],
        Detect::Outlier(leaf) => vec![Leaf::Outlier(leaf.clone())],
        Detect::Composite { .. } => Vec::new(),
    }
}

/// The names a formula reads; none when it doesn't parse.
fn formula_names(expression: &str) -> Vec<String> {
    parse_formula(expression)
        .map(|tree| formula_refs(&tree))
        .unwrap_or_default()
}

/// `monitor_conditions._group_keys_by_name`: each query, trace operator and formula, by name, to
/// its group keys. A formula takes the keys of its first grouped operand.
fn group_keys_by_name(doc: &Monitor) -> BTreeMap<String, Vec<String>> {
    let mut keys: BTreeMap<String, Vec<String>> = doc
        .queries
        .iter()
        .map(|q| (q.name.clone(), q.group_by.clone()))
        .collect();
    for operator in &doc.trace_operators {
        keys.insert(operator.name.clone(), operator.group_by.clone());
    }
    for formula in &doc.formulas {
        let taken = formula_names(&formula.expression)
            .iter()
            .find_map(|name| keys.get(name).filter(|k| !k.is_empty()).cloned())
            .unwrap_or_default();
        keys.insert(formula.name.clone(), taken);
    }
    keys
}

/// `monitor_conditions._detect_group_keys`: the group keys of what `detect` compares.
fn detect_group_keys(doc: &Monitor) -> Result<Vec<String>, Vec<String>> {
    if let Detect::Threshold(threshold) = &doc.detect {
        if threshold.min_share_of_groups.is_some() {
            return Ok(Vec::new());
        }
    }
    let by_name = group_keys_by_name(doc);
    let grouped: Vec<(String, Vec<String>)> = leaves(doc)
        .iter()
        .filter_map(|leaf| {
            by_name
                .get(leaf.on())
                .filter(|keys| !keys.is_empty())
                .map(|keys| (leaf.on().to_owned(), keys.clone()))
        })
        .collect();
    let mut shapes: Vec<Vec<String>> = grouped
        .iter()
        .map(|(_, keys)| {
            let mut sorted = keys.clone();
            sorted.sort();
            sorted
        })
        .collect();
    shapes.sort();
    shapes.dedup();
    if shapes.len() > 1 {
        let detail: Vec<String> = grouped
            .iter()
            .map(|(on, keys)| format!("{on} groups by {}", py_list(keys)))
            .collect();
        return Err(source_error(
            "detect.conditions",
            &format!("the conditions group differently: {}", detail.join(", ")),
            "compare names that use the same groupBy, or ungrouped ones that apply to every group",
        ));
    }
    Ok(grouped
        .into_iter()
        .next()
        .map(|(_, keys)| keys)
        .unwrap_or_default())
}

/// `monitor_conditions._window_seconds`: the longest window a query reads, within a monitor's
/// bounds.
fn window_seconds(doc: &Monitor) -> Result<i64, Vec<String>> {
    let longest = doc
        .queries
        .iter()
        .filter_map(|q| q.window.as_ref().or(doc.window.as_ref()))
        .map(|window| window.seconds())
        .max();
    let Some(longest) = longest else {
        return Err(source_error(
            "window",
            "no window",
            "set \"window\" (e.g. \"15m\"), or a window on every query",
        ));
    };
    if longest < MIN_WINDOW_SECONDS {
        return Err(source_error(
            "window",
            &format!("a window of {longest}s is shorter than a monitor's 1m minimum"),
            "use \"1m\" or longer",
        ));
    }
    if longest > MAX_WINDOW_SECONDS {
        return Err(source_error(
            "window",
            &format!("a window of {longest}s is longer than a monitor's 30d maximum"),
            "use \"30d\" or shorter",
        ));
    }
    Ok(longest)
}

fn comparator_name(op: Comparator) -> &'static str {
    match op {
        Comparator::Gt => "gt",
        Comparator::Ge => "gte",
        Comparator::Lt => "lt",
        Comparator::Le => "lte",
        Comparator::Eq => "eq",
        Comparator::Ne => "neq",
    }
}

/// `monitor_conditions._threshold_copy`: the first comparing leaf as `{comparator, value}`.
fn threshold_copy(doc: &Monitor) -> Option<Value> {
    leaves(doc).iter().find_map(|leaf| match leaf {
        Leaf::Threshold(t) => Some(json!({"comparator": comparator_name(t.op), "value": t.value})),
        Leaf::Forecast(f) => Some(json!({"comparator": comparator_name(f.op), "value": f.value})),
        _ => None,
    })
}

/// The monitor fields a condition decides.
struct ConditionFields {
    window: i64,
    cadence: i64,
    keys: Vec<String>,
    threshold: Option<Value>,
}

/// `monitor_conditions.condition_monitor_fields`.
fn condition_monitor_fields(doc: &Monitor) -> Result<ConditionFields, Vec<String>> {
    let keys = detect_group_keys(doc)?;
    let keys = validate_group_by_keys(&json!(keys)).map_err(|problem| {
        source_error(
            "detect",
            &format!("its groupBy can't be a monitor's alert identity: {problem}"),
            "group by at most 4 distinct dotted attribute names such as http.route",
        )
    })?;
    let window = window_seconds(doc)?;
    let cadence = CONDITION_CADENCE_SECONDS
        .iter()
        .find(|(name, _)| *name == doc.cadence)
        .map(|(_, seconds)| *seconds)
        .ok_or_else(|| {
            source_error(
                "cadence",
                &format!("{} isn't a monitor cadence", str_repr(&doc.cadence)),
                "use 1m, 5m, 15m, 1h, 2h or 6h",
            )
        })?;
    Ok(ConditionFields {
        window,
        cadence,
        keys,
        threshold: threshold_copy(doc),
    })
}

/// What the language's checks say, as admission's repair lines. A text the parser can't answer,
/// or a part of the language not ported, is refused rather than saved unchecked.
fn fail_lines(fail: Fail) -> Vec<String> {
    match fail {
        Fail::Condition(error) => {
            let path = if error.path.is_empty() {
                "condition"
            } else {
                error.path.as_str()
            };
            vec![issue(path, &error.message, &error.fix)]
        }
        Fail::QueryFailed(text) => vec![issue("condition", &text, "")],
        Fail::Refused(Refusal::Condition(error)) => fail_lines(Fail::Condition(error)),
        Fail::Refused(Refusal::Unsupported { feature }) => source_error(
            "condition",
            &format!("this server can't check {feature} yet"),
            "write the condition without it",
        ),
        Fail::Refused(Refusal::NoTree { what, .. }) => source_error(
            "condition",
            &format!("this server can't check this {what} text"),
            "simplify the text",
        ),
        Fail::Refused(Refusal::Invalid { problem }) => source_error(
            "condition",
            &format!("the condition can't be checked: {problem}"),
            "",
        ),
    }
}

/// A value outside a literal's set, worded as the hosted API words it: `Input should be '1m', '5m'
/// or '15m'`, where the language's reader writes `Input should be one of 1m, 5m, 15m`.
fn literal_wording(line: String) -> String {
    const READER: &str = ": Input should be one of ";
    let Some(at) = line.find(READER) else {
        return line;
    };
    let rest = &line[at + READER.len()..];
    let (items, fix) = rest
        .split_once("; ")
        .map_or((rest, None), |(i, f)| (i, Some(f)));
    let quoted: Vec<String> = items.split(", ").map(str_repr).collect();
    let listed = match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, others)) => format!("{} or {last}", others.join(", ")),
        None => String::new(),
    };
    let fix = fix.map(|fix| format!("; {fix}")).unwrap_or_default();
    format!("{}: Input should be {listed}{fix}", &line[..at])
}

/// `monitor_conditions.decode_condition_source` with `validate_condition`'s text checks: the
/// document a source holds, or the repair lines.
fn decode(source_config: &Value) -> Result<ConditionSource, Vec<String>> {
    let source = decode_condition_source(&to_ql(source_config)).map_err(|e| {
        e.errors
            .into_iter()
            .map(literal_wording)
            .collect::<Vec<_>>()
    })?;
    // With the trace operators' own checks: a document they pass decodes, and admission's
    // compile check refuses it as the hosted API does.
    match struct_ql::validate::decode_problems_with_trace_operators(
        &source.document,
        parser().as_ref(),
    ) {
        Ok(problems) if problems.is_empty() => Ok(source),
        Ok(problems) => Err(problems),
        Err(fail) => Err(fail_lines(fail)),
    }
}

/// `monitor_conditions.admit_condition`: everything a write checks before saving a condition
/// source; no query runs.
pub(crate) fn admit_condition(source_config: &Value) -> Result<AdmittedCondition, Vec<String>> {
    let source = decode(source_config)?;
    let doc = &source.document;
    refuse_several_anomalies(doc).map_err(|e| e.errors)?;
    check_each_new_row(doc).map_err(|e| e.errors)?;
    struct_ql::evaluate::check_condition(doc, parser().as_ref()).map_err(fail_lines)?;
    let fields = condition_monitor_fields(doc)?;
    let preset = match &source.preset {
        Some(preset) => json!({"id": preset.id, "version": from_ql(&Json::Int(preset.version))}),
        None => Value::Null,
    };
    Ok(AdmittedCondition {
        source_config: json!({"condition": from_ql(&doc.dump()), "preset": preset}),
        evaluation_window_seconds: fields.window,
        cadence_seconds: fields.cadence,
        group_by_keys: fields.keys,
        threshold: fields.threshold,
    })
}

/// Create-time presentation gate (`MonitorService._new_definition`): a new condition monitor must
/// declare `presentation.headline`, or for `all` and `any` `presentation.headlines` covering every
/// leaf. Not called on updates, previews or shared decoding, so legacy monitors remain editable.
///
/// [`struct_alerts::preview`] derives the verdict, reason and suggested block from the
/// admitted document and request name. Instrument metadata supplies units and descriptions
/// but no display names, so suggestions use the metric name and built-in group nouns.
///
/// The block keeps Python's key order (`struct_ql::json::Json`). A document the parser gives the
/// port no answer for (admission lets none through, as it reads the same filters with the same
/// parser) is still refused, with the least block that saves: `{"headline": "{value}"}`.
pub(crate) fn check_required_presentation(
    source_config: &Value,
    name: &str,
) -> Result<(), (String, Json)> {
    let Ok(source) = decode_condition_source(&to_ql(source_config)) else {
        return Ok(());
    };
    let doc = &source.document;
    let (has_presentation, problem) = preview::has_required_presentation(doc);
    if has_presentation {
        return Ok(());
    }
    let suggested = preview::suggest_presentation(
        doc,
        name,
        &no_metric_display(),
        &BTreeMap::new(),
        parser().as_ref(),
    )
    .unwrap_or_else(|| {
        tracing::warn!("the suggested presentation has no answer for an admitted document");
        Json::Object(vec![("headline".into(), Json::Str("{value}".into()))])
    });
    Err((
        problem
            .unwrap_or("presentation.headline is required")
            .to_owned(),
        suggested,
    ))
}

/// `monitor_service._threshold_problem`: why a sent threshold can't be saved beside a condition, or
/// `None` when it equals the copy the condition derives or the one stored before.
pub(crate) fn threshold_problem(
    sent: Option<&Value>,
    derived: Option<&Value>,
    stored: Option<&Value>,
) -> Option<String> {
    let sent = sent.filter(|v| !v.is_null())?;
    let stored = stored.filter(|v| !v.is_null());
    let same = |copy: Option<&Value>| {
        copy.is_some_and(|copy| {
            py_str(sent.get("comparator")) == py_str(copy.get("comparator"))
                && sent.get("value").map_or(Some(0.0), py_float)
                    == copy.get("value").map_or(Some(0.0), py_float)
        })
    };
    if same(derived) || same(stored) {
        return None;
    }
    let g = |value: Option<&Value>| format_g(value.and_then(py_float).unwrap_or(f64::NAN));
    let mut what = match derived.filter(|d| truthy(d)) {
        Some(derived) => format!(
            "the condition's detect comparison ({} {})",
            py_str(derived.get("comparator")),
            g(derived.get("value"))
        ),
        None => "the condition's detect, which has no comparison".into(),
    };
    if let Some(stored) = stored {
        if !same(derived) {
            what.push_str(&format!(
                " and from the monitor's stored copy ({} {})",
                py_str(stored.get("comparator")),
                g(stored.get("value"))
            ));
        }
    }
    Some(format!(
        "threshold: {} {} differs from {what}; leave it out, or send the monitor back as it read \
         it, and change detect.value in sourceConfig.condition instead",
        py_str(sent.get("comparator")),
        py_str(sent.get("value"))
    ))
}

/// `monitor_service.check_condition_fields`: a window, cadence, group keys or threshold sent with a
/// condition must be the ones it decides. Empty group keys count as not sent.
pub(crate) fn check_condition_fields(
    admitted: &AdmittedCondition,
    evaluation_window_seconds: Option<i64>,
    cadence_seconds: Option<i64>,
    group_by_keys: &[String],
    threshold: Option<&Value>,
    stored_threshold: Option<&Value>,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if let Some(problem) =
        threshold_problem(threshold, admitted.threshold.as_ref(), stored_threshold)
    {
        errors.push(problem);
    }
    if let Some(window) = evaluation_window_seconds {
        if window != admitted.evaluation_window_seconds {
            errors.push(format!(
                "evaluationWindowSeconds: {window} differs from the condition's window ({}s); leave \
                 it out and change the condition's window instead",
                admitted.evaluation_window_seconds
            ));
        }
    }
    if let Some(cadence) = cadence_seconds {
        if cadence != admitted.cadence_seconds {
            errors.push(format!(
                "cadenceSeconds: {cadence} differs from the condition's cadence ({}s); leave it out \
                 and change the condition's cadence instead",
                admitted.cadence_seconds
            ));
        }
    }
    if !group_by_keys.is_empty() {
        let mut sent = group_by_keys.to_vec();
        let mut decided = admitted.group_by_keys.clone();
        sent.sort();
        decided.sort();
        if sent != decided {
            errors.push(format!(
                "groupByKeys: {} differs from the groupBy of what the condition's detect compares \
                 ({}); leave it out and change the condition's groupBy instead",
                py_list(group_by_keys),
                py_list(&admitted.group_by_keys)
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Whether a stored condition source emits each new row.
fn is_each_new_row(source_config: &Value) -> bool {
    source_config
        .get("condition")
        .filter(|condition| condition.is_object())
        .and_then(|condition| condition.get("mode"))
        == Some(&Value::String("each_new_row".into()))
}

/// `monitor_service._refuse_each_new_row_hold`: each new row alerts on each batch at once, so a
/// for-duration has nothing to hold.
pub(crate) fn refuse_each_new_row_hold(
    source_config: &Value,
    for_seconds: i64,
) -> Result<(), Vec<String>> {
    if for_seconds > 0 && is_each_new_row(source_config) {
        return Err(vec![format!(
            "forSeconds: {for_seconds} doesn't apply to each_new_row, which alerts on each batch of \
             new rows at once; leave it out or send 0"
        )]);
    }
    Ok(())
}

/// The condition an expanded preset stores, admitted as any condition is.
fn admit_expanded(
    expanded: monitor_presets::ExpandedPreset,
) -> Result<AdmittedCondition, Vec<String>> {
    let preset = expanded
        .source
        .preset
        .map(|preset| json!({"id": preset.id, "version": from_ql(&Json::Int(preset.version))}));
    admit_condition(&json!({
        "condition": from_ql(&expanded.document),
        "preset": preset.unwrap_or(Value::Null),
    }))
}

/// `monitor_presets.template_condition`: a template monitor's form as the condition its checks
/// run. Err: the text the refusal carries (`str` of Python's error).
pub(crate) fn template_condition(
    source_config: &Value,
    threshold: &Value,
    evaluation_window_seconds: i64,
    cadence_seconds: Option<i64>,
    group_by_keys: &[String],
) -> Result<AdmittedCondition, String> {
    let config = to_ql(source_config);
    let limit = threshold_ql(threshold);
    let form = TemplateForm {
        source_config: &config,
        threshold: &limit,
        evaluation_window_seconds: Some(evaluation_window_seconds),
        cadence_seconds,
        group_by_keys,
    };
    let expanded = monitor_presets::template_condition(form).map_err(|e| e.text())?;
    admit_expanded(expanded).map_err(|errors| errors.join(" | "))
}

/// `MonitorService.expand_preset`: the `sourceConfig` a monitor made from this preset's form
/// stores, or the repair lines of an `invalid_preset` refusal.
pub(crate) fn expand_preset(
    preset_id: &str,
    params: &Value,
    comparator: &str,
    value: f64,
    evaluation_window_seconds: i64,
    cadence_seconds: i64,
    group_by_keys: &[String],
) -> Result<Value, Vec<String>> {
    let params: Vec<(Json, Json)> = match to_ql(params) {
        Json::Object(items) => items
            .into_iter()
            .map(|(key, value)| (Json::Str(key), value))
            .collect(),
        _ => Vec::new(),
    };
    let expanded = monitor_presets::expand_preset(
        preset_id,
        &params,
        comparator,
        value,
        evaluation_window_seconds,
        cadence_seconds,
        group_by_keys,
    )
    .map_err(|e| e.errors)?;
    admit_expanded(expanded).map(|admitted| admitted.source_config)
}

/// What `monitor_presets.template_condition` says of a template it has no condition form for.
const NO_CONDITION_FIX: &str = "write a condition monitor instead (sourceType \"condition\"; GET /api/monitors/presets lists the forms POST /api/monitors/presets/expand turns into one)";

/// The template a template monitor's form names, as `monitor_presets.template_condition` reads it:
/// `template_id`, else the older `templateId`, as Python's `str()` of it, or `""` when it names
/// none. `None` when the source config doesn't read as a `dict`, which the language refuses first.
fn named_template(source_config: &Value) -> Option<String> {
    let config = monitor_presets::py_dict(&to_ql(source_config)).ok()?;
    let param = |name: &str| {
        config
            .iter()
            .find(|(key, _)| matches!(key, Json::Str(text) if text == name))
            .map(|(_, value)| value)
    };
    Some(
        param("template_id")
            .or_else(|| param("templateId"))
            .filter(|value| value.truthy())
            .map_or_else(String::new, Json::py_str),
    )
}

/// For a new template monitor, an update that checks one again and a template's preview: the
/// language's refusal of a template it has no condition form for (`template_condition`'s text), for
/// a template `catalog` doesn't list, before its form is expanded. `None` for a template the
/// catalog lists, and for a form the language refuses before reading its template.
pub(crate) fn unoffered_template(
    catalog: &MonitorCatalog,
    source_config: &Value,
) -> Option<String> {
    let id = named_template(source_config)?;
    if catalog.is_template(&id) {
        return None;
    }
    let shown = if id.is_empty() {
        "unnamed"
    } else {
        id.as_str()
    };
    Some(issue(
        "sourceConfig.template_id",
        &format!(
            "the {shown} template has no condition form, and monitors read telemetry only through \
             conditions"
        ),
        NO_CONDITION_FIX,
    ))
}

/// For a preset's expansion: the language's refusal of a preset it doesn't know
/// (`expand_preset`'s text), for a preset `catalog` doesn't list, naming those it lists, before the
/// form is expanded.
pub(crate) fn unoffered_preset(catalog: &MonitorCatalog, preset_id: &str) -> Option<Vec<String>> {
    if catalog.is_preset(preset_id) {
        return None;
    }
    Some(vec![issue(
        "presetId",
        &format!("unknown preset {}", str_repr(preset_id)),
        &format!("use one of: {}", catalog.preset_ids().join(", ")),
    )])
}

/// The start of the language's refusal of a condition's preset id that isn't one, which names a
/// preset as its example (`decode_condition_source`).
const PRESET_ID_EXAMPLE: &str = "sourceConfig.preset.id: must be a preset id such as ";

/// An admission's refusal lines as the server presents them: the language's whole hints that name a
/// preset `catalog` doesn't list (a preset id's example) or a named set `named_sets` doesn't hold
/// (an unknown set's fix, [`named_sets::presented_lines`]) name ones they do. Every other line is
/// the language's own.
pub(crate) fn presented(
    catalog: &MonitorCatalog,
    named_sets: &[Arc<NamedSetTimeline>],
    lines: Vec<String>,
) -> Vec<String> {
    named_sets::presented_lines(named_sets, lines)
        .into_iter()
        .map(|line| {
            let Some((example, fix)) = line
                .strip_prefix(PRESET_ID_EXAMPLE)
                .and_then(|rest| rest.split_once("; "))
            else {
                return line;
            };
            if catalog.is_preset(example) {
                return line;
            }
            match first_preset(catalog) {
                Some(offered) => format!("{PRESET_ID_EXAMPLE}{offered}; {fix}"),
                None => format!("sourceConfig.preset.id: must be a preset id; {fix}"),
            }
        })
        .collect()
}

/// The first preset `catalog` lists, in its order.
fn first_preset(catalog: &MonitorCatalog) -> Option<&str> {
    catalog
        .presets()
        .get("presets")
        .and_then(Value::as_array)
        .and_then(|presets| presets.first())
        .and_then(|preset| preset.get("id"))
        .and_then(Value::as_str)
}

// ── Defaults and read models ──

/// `monitor_service._resolve_no_data_behavior`: a requested no-data behavior, else the
/// recommendation of the template (or the preset's template) in `catalog`, else `ignore`.
pub(crate) fn resolve_no_data_behavior(
    catalog: &MonitorCatalog,
    source_type: &str,
    source_config: &Value,
    requested: Option<&str>,
) -> String {
    if let Some(requested) = requested {
        return requested.to_owned();
    }
    let template_id = match source_type {
        "template" => source_config.get("template_id").cloned(),
        "condition" => source_config
            .get("preset")
            .filter(|preset| preset.is_object())
            .and_then(|preset| preset.get("id"))
            .cloned(),
        _ => None,
    };
    match template_id.filter(truthy) {
        Some(id) => {
            let id = match &id {
                Value::String(text) => text.clone(),
                other => py_str(Some(other)),
            };
            catalog
                .template(&id)
                .and_then(|t| t.get("recommendedNoDataBehavior"))
                .and_then(Value::as_str)
                .unwrap_or("ignore")
                .to_owned()
        }
        None => "ignore".into(),
    }
}

/// When a monitor's anomaly bands were trained: per band version, the oldest training time and
/// how many groups have bands.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct BandSummary {
    pub oldest_trained_at: BTreeMap<String, DateTime<Utc>>,
    pub groups: BTreeMap<String, i64>,
}

/// Whether bands are trained for a stored document: a document and a detect that are objects, with
/// one anomaly to train.
fn has_anomaly(document: &Json) -> bool {
    matches!(document, Json::Object(_))
        && matches!(document.get("detect"), Some(Json::Object(_)))
        && matches!(
            struct_ql::band_training::anomaly_target(document),
            Ok(Some(_))
        )
}

/// `monitor_anomaly_bands.anomaly_band_state` for a stored monitor: `learning` until bands exist for
/// its current document, `stale` when the oldest is over 48 hours old, else `ready`; `None` for a
/// monitor without an anomaly.
pub(crate) fn anomaly_band_state(
    source_type: &str,
    source_config: &Value,
    summary: Option<&BandSummary>,
    now: DateTime<Utc>,
) -> Option<&'static str> {
    if source_type != "condition" || !source_config.is_object() {
        return None;
    }
    let document = to_ql(source_config.get("condition").unwrap_or(&Value::Null));
    if !has_anomaly(&document) {
        return None;
    }
    let version = struct_ql::band_training::band_version(&document);
    let Some(oldest) = summary.and_then(|s| s.oldest_trained_at.get(&version)) else {
        return Some("learning");
    };
    if now - *oldest > Duration::hours(BANDS_STALE_AFTER_HOURS) {
        Some("stale")
    } else {
        Some("ready")
    }
}

// ── The one-line summary ──

const MAX_FILTER: usize = 80;

fn op_text(op: Comparator) -> &'static str {
    match op {
        Comparator::Gt => ">",
        Comparator::Ge => "≥",
        Comparator::Lt => "<",
        Comparator::Le => "≤",
        Comparator::Eq => "=",
        Comparator::Ne => "≠",
    }
}

fn comparator_text(name: &str) -> &'static str {
    match name {
        "gt" => ">",
        "gte" => "≥",
        "lt" => "<",
        "lte" => "≤",
        "eq" => "=",
        "neq" => "≠",
        _ => "?",
    }
}

/// A value as the evaluator compares it: `5.0` reads `5`.
fn number(value: f64) -> String {
    let text = float_repr(value);
    match text.strip_suffix(".0") {
        Some(whole) => whole.to_owned(),
        None => text,
    }
}

fn share(value: f64) -> String {
    format!(
        "{}%",
        number(struct_monitors::pyjson::round_float(value * 100.0, 9))
    )
}

fn signal_noun(query: &Query) -> &'static str {
    match query.signal.as_str() {
        "traces" => "spans",
        "logs" => "log lines",
        other => other,
    }
}

fn aggregation_words(aggregation: &str, noun: &str) -> String {
    let (name, rest) = aggregation.split_once('(').unwrap_or((aggregation, ""));
    let argument = rest.trim_end_matches(')').trim();
    let name = name.trim().to_lowercase();
    match name.as_str() {
        "count" | "" => format!("count of {noun}"),
        "rate" => format!("rate of {noun}"),
        "count_distinct" | "countdistinct" => format!("distinct {argument} of {noun}"),
        _ if argument.is_empty() => format!("{name} of {noun}"),
        _ => format!("{name} {argument} of {noun}"),
    }
}

/// A query's window when it differs from the document's.
fn own_window<'a>(doc: &Monitor, query: &'a Query) -> Option<&'a str> {
    let window = query.window.as_ref()?;
    match &doc.window {
        Some(doc_window) if doc_window.text() == window.text() => None,
        _ => Some(window.text()),
    }
}

fn time_words(doc: &Monitor, query: &Query) -> String {
    let mut words = own_window(doc, query)
        .map(|window| format!(" over {window}"))
        .unwrap_or_default();
    if let Some(shift) = &query.shift {
        words.push_str(&format!(", {} earlier", shift.text()));
    }
    words
}

fn filter_words(filter: &str) -> String {
    if filter.chars().count() <= MAX_FILTER {
        filter.to_owned()
    } else {
        let start: String = filter.chars().take(MAX_FILTER - 1).collect();
        format!("{start}…")
    }
}

fn query_words(doc: &Monitor, query: &Query) -> String {
    let mut words = match &query.metric {
        Some(metric) => {
            let series = match metric.time {
                Some(time) => format!("{} {}", time.as_str(), metric.metric),
                None => metric.metric.clone(),
            };
            format!("{} of {series}", metric.space)
        }
        None => {
            let mut noun = signal_noun(query).to_owned();
            if let Some(entity) = &query.per_entity {
                noun = format!(
                    "{} per {}",
                    aggregation_words(&entity.aggregation, &noun),
                    entity.by.join(", ")
                );
            }
            aggregation_words(query.aggregation_or("count()"), &noun)
        }
    };
    if let Some(filter) = query.filter_text() {
        words.push_str(&format!(" where {}", filter_words(filter)));
    }
    words + &time_words(doc, query)
}

fn formula_queries<'a>(doc: &'a Monitor, expression: &str) -> Vec<&'a Query> {
    let names = formula_names(expression);
    doc.queries
        .iter()
        .filter(|query| names.contains(&query.name))
        .collect()
}

/// Words for the compared name, its unit suffix, and whether the words state its window.
fn subject(doc: &Monitor, name: &str) -> (String, String, bool) {
    if let Some(formula) = doc.formulas.iter().find(|f| f.name == name) {
        let unit = if formula.unit == "%" {
            "%".to_owned()
        } else if formula.unit != "1" {
            format!(" {}", formula.unit)
        } else {
            String::new()
        };
        let mut words = format!("{} = {}", formula.name, formula.expression);
        let reads = formula_queries(doc, &formula.expression);
        let operands: Vec<&&Query> = reads
            .iter()
            .filter(|q| own_window(doc, q).is_some() || q.shift.is_some())
            .collect();
        if !operands.is_empty() {
            let parts: Vec<String> = operands
                .iter()
                .map(|q| format!("{}{}", q.name, time_words(doc, q)))
                .collect();
            words.push_str(&format!(" ({})", parts.join("; ")));
        }
        let own = !operands.is_empty() && reads.iter().all(|q| own_window(doc, q).is_some());
        return (words, unit, own);
    }
    if let Some(query) = doc.queries.iter().find(|q| q.name == name) {
        return (
            query_words(doc, query),
            String::new(),
            own_window(doc, query).is_some(),
        );
    }
    (name.to_owned(), String::new(), false)
}

fn measured_keys(doc: &Monitor, name: &str) -> Vec<String> {
    if let Some(query) = doc.queries.iter().find(|q| q.name == name) {
        return query.group_by.clone();
    }
    if let Some(formula) = doc.formulas.iter().find(|f| f.name == name) {
        if let Some(query) = formula_queries(doc, &formula.expression)
            .into_iter()
            .find(|q| !q.group_by.is_empty())
        {
            return query.group_by.clone();
        }
    }
    Vec::new()
}

fn share_words(doc: &Monitor, on: &str, min_share: Option<f64>) -> String {
    let Some(min_share) = min_share.filter(|share| *share != 0.0) else {
        return String::new();
    };
    let keys = measured_keys(doc, on);
    let groups = if keys.is_empty() {
        "groups".to_owned()
    } else {
        format!("{} groups", keys.join(", "))
    };
    format!(" in at least {} of {groups}", share(min_share))
}

fn leaf_words(doc: &Monitor, leaf: &Leaf) -> String {
    match leaf {
        Leaf::Threshold(t) => {
            let (subject, unit, _) = subject(doc, &t.on);
            format!(
                "{subject} {} {}{unit}{}",
                op_text(t.op),
                number(t.value),
                share_words(doc, &t.on, t.min_share_of_groups)
            )
        }
        Leaf::Forecast(f) => {
            let (subject, unit, _) = subject(doc, &f.on);
            format!(
                "{subject} forecast over {} {} {}{unit}",
                f.horizon.text(),
                op_text(f.op),
                number(f.value)
            )
        }
        Leaf::Anomaly(a) => {
            let (subject, _, _) = subject(doc, &a.on);
            let direction = match a.direction.as_str() {
                "both" => "high or low",
                "above" => "high",
                _ => "low",
            };
            format!(
                "{subject} unusually {direction} over {} of per-minute points",
                a.trigger.within.text()
            )
        }
        Leaf::Outlier(o) => {
            let (subject, _, _) = subject(doc, &o.on);
            format!("{subject} an outlier among its groups")
        }
    }
}

fn group_words(keys: &[String]) -> String {
    if keys.is_empty() {
        String::new()
    } else {
        format!(" by {}", keys.join(", "))
    }
}

fn window_words(doc: &Monitor, stated: bool) -> String {
    match &doc.window {
        Some(window) if !stated => format!(" over {}", window.text()),
        _ => String::new(),
    }
}

fn states_window(doc: &Monitor, leaf: &Leaf) -> bool {
    match leaf {
        Leaf::Anomaly(_) => true,
        other => subject(doc, other.on()).2,
    }
}

/// The detect's compared name: what each new row reads.
fn detect_subject(detect: &Detect) -> Option<&str> {
    match detect {
        Detect::Threshold(t) => Some(&t.on),
        Detect::Anomaly(a) => Some(&a.on),
        Detect::Forecast(f) => Some(&f.on),
        Detect::Outlier(o) => Some(&o.on),
        Detect::Composite { .. } | Detect::Compound(_) => None,
    }
}

fn each_new_row_words(doc: &Monitor) -> Option<String> {
    if doc.mode != "each_new_row" {
        return None;
    }
    let name = detect_subject(&doc.detect);
    let query = doc
        .queries
        .iter()
        .find(|q| Some(q.name.as_str()) == name)
        .or_else(|| doc.queries.first())?;
    let where_words = query
        .filter_text()
        .map(|filter| format!(" where {}", filter_words(filter)))
        .unwrap_or_default();
    let first = doc
        .window
        .as_ref()
        .map(|window| format!(" (the first check reads the last {})", window.text()))
        .unwrap_or_default();
    Some(format!(
        "each new batch of {}{where_words} since the previous check{first}",
        signal_noun(query)
    ))
}

/// `monitor_card_summary.condition_card_summary`.
fn condition_card_summary(doc: &Monitor, group_by_keys: &[String]) -> String {
    if let Some(words) = each_new_row_words(doc) {
        return words;
    }
    match &doc.detect {
        Detect::Compound(compound) => {
            let joined: Vec<String> = compound
                .conditions
                .iter()
                .map(|leaf| leaf_words(doc, leaf))
                .collect();
            let kind = if compound.kind.as_str() == "all" {
                "all"
            } else {
                "any"
            };
            let stated = compound
                .conditions
                .iter()
                .all(|leaf| states_window(doc, leaf));
            format!(
                "{kind} of ({}){}{}",
                joined.join(", "),
                group_words(group_by_keys),
                window_words(doc, stated)
            )
        }
        Detect::Threshold(t) => {
            let (subject, unit, stated) = subject(doc, &t.on);
            format!(
                "{subject}{}{} {} {}{unit}{}",
                group_words(group_by_keys),
                window_words(doc, stated),
                op_text(t.op),
                number(t.value),
                share_words(doc, &t.on, t.min_share_of_groups)
            )
        }
        Detect::Composite { expression } => format!(
            "{expression}{}{}",
            group_words(group_by_keys),
            window_words(doc, false)
        ),
        other => {
            let leaf = match other {
                Detect::Anomaly(a) => Leaf::Anomaly(a.clone()),
                Detect::Forecast(f) => Leaf::Forecast(f.clone()),
                Detect::Outlier(o) => Leaf::Outlier(o.clone()),
                _ => return String::new(),
            };
            format!(
                "{}{}{}",
                leaf_words(doc, &leaf),
                group_words(group_by_keys),
                window_words(doc, states_window(doc, &leaf))
            )
        }
    }
}

/// `monitor_card_summary.template_card_summary`: from the template's display name in `catalog`.
fn template_card_summary(
    catalog: &MonitorCatalog,
    source_config: &Value,
    threshold: &Value,
    window_seconds: i64,
    group_by_keys: &[String],
) -> Option<String> {
    let id = match source_config.get("template_id") {
        Some(Value::String(id)) => id.clone(),
        Some(other) if truthy(other) => py_str(Some(other)),
        _ => String::new(),
    };
    let name = catalog.template(&id)?.get("displayName")?.as_str()?;
    let window = if window_seconds.rem_euclid(60) == 0 {
        format!("{}m", window_seconds.div_euclid(60))
    } else {
        format!("{window_seconds}s")
    };
    let mut comparison = String::new();
    if truthy(threshold) {
        let comparator = comparator_text(&py_str(threshold.get("comparator")));
        let value = match threshold.get("value") {
            None => 0.0,
            Some(value) => py_float(value)?,
        };
        comparison = format!(" {comparator} {}", number(value));
    }
    Some(format!(
        "{name}{} over {window}{comparison}",
        group_words(group_by_keys)
    ))
}

/// `monitor_service._card_summary`: the plain-language line a stored monitor reads with; `None`
/// for a source that doesn't decode or a template not in `catalog`.
pub(crate) fn card_summary(
    catalog: &MonitorCatalog,
    source_type: &str,
    source_config: &Value,
    threshold: &Value,
    window_seconds: i64,
    group_by_keys: &[String],
) -> Option<String> {
    match source_type {
        "condition" => {
            let source = decode(source_config).ok()?;
            Some(condition_card_summary(&source.document, group_by_keys))
        }
        "template" => template_card_summary(
            catalog,
            &canonical_source_config(source_config),
            threshold,
            window_seconds,
            group_by_keys,
        ),
        _ => None,
    }
}

pub(crate) mod goldens;

#[cfg(test)]
mod tests;
