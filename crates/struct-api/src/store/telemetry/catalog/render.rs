//! A listing as the hosted tool returns it (`describe_snapshot`, `_field_json`, `_metric_json`,
//! `_page_of`, `with_known_keys` and `_with_discovery_notice`).

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};
use struct_ql::contract::Signal;
use struct_ql::fields::ENVIRONMENT_KEYS;
use struct_ql::pyfmt::{py_round, str_repr};
use struct_ql::scope::ReadScope;

use super::rank::{did_you_mean, rank, search_terms};
use super::{
    attribute_name, CatalogField, CatalogMetric, Failure, Precision, SignalSnapshot, Source,
    KEY_LIMIT, MAX_PAGE_SIZE, SERVICES_SHOWN,
};
use crate::store::telemetry::known::is_hidden;
use crate::store::telemetry::KnownFields;

/// One standard field of a signal, as the guide describes it: its name, type and unit, in the
/// order of `fields.STANDARD`.
type Standard = (&'static str, &'static str, Option<&'static str>);

const TRACES_STANDARD: &[Standard] = &[
    ("service.name", "string", None),
    ("span.name", "string", None),
    ("scope.name", "string", None),
    ("scope.version", "string", None),
    (
        "kind",
        "enum: server, client, internal, producer, consumer, unspecified",
        None,
    ),
    ("status", "enum: ok, error, unset", None),
    ("duration", "number", Some("ms")),
    ("status.message", "string", None),
    ("trace_id", "string", None),
    ("span_id", "string", None),
    ("parent_span_id", "string", None),
    ("timestamp", "time", Some("s")),
    ("struct.observation.id", "set", None),
];

const LOGS_STANDARD: &[Standard] = &[
    ("service.name", "string", None),
    (
        "log.event_name",
        "string (OTel EventName, separate from event.name attributes)",
        None,
    ),
    ("severity_text", "string", None),
    ("scope.name", "string", None),
    ("scope.version", "string", None),
    ("severity_number", "number (17+ is ERROR)", None),
    ("body", "string (a bare 'text' filter searches it)", None),
    ("trace_id", "string", None),
    ("span_id", "string", None),
    ("timestamp", "time", Some("s")),
    ("id", "string", None),
    ("struct.observation.id", "set", None),
];

const METRICS_STANDARD: &[Standard] = &[
    ("service.name", "string", None),
    ("scope.name", "string", None),
    ("scope.version", "string", None),
];

/// The signal's standard fields, in order.
pub(super) fn standard(signal: Signal) -> &'static [Standard] {
    match signal {
        Signal::Traces => TRACES_STANDARD,
        Signal::Logs => LOGS_STANDARD,
        Signal::Metrics => METRICS_STANDARD,
    }
}

/// The names of the signal's standard fields.
pub(super) fn standard_names(signal: Signal) -> Vec<&'static str> {
    standard(signal).iter().map(|(name, _, _)| *name).collect()
}

/// `_field_json`: a field as a listing shows it. `sampled` is the listing's sample size, the share's
/// denominator unless the field's map widened alone.
pub(super) fn field_json(field: &CatalogField, sampled: i64) -> Value {
    if !field.sampled {
        return json!({"name": field.name, "sampled": false});
    }
    let mut out = Map::new();
    out.insert("name".into(), json!(field.name));
    out.insert("type".into(), json!(field.kind));
    if let Some(unit) = field.unit {
        out.insert("unit".into(), json!(unit));
    }
    let denominator = field.sampled_rows.unwrap_or(sampled);
    if field.source != Source::Standard && denominator != 0 {
        let share = py_round(field.rows as f64 / denominator as f64, 3).unwrap_or(f64::NAN);
        out.insert("share".into(), float(share));
    }
    if !field.top_values.is_empty() {
        out.insert("values".into(), json!(field.top_values));
    }
    Value::Object(out)
}

/// A float as the hosted answer writes it: a number, or `null` for NaN and the infinities.
pub(super) fn float(value: f64) -> Value {
    serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// The first `count` characters of `text` (`text[:count]`).
fn prefix(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

/// `_metric_json`: a metric as a listing shows it.
pub(super) fn metric_json(metric: &CatalogMetric) -> Value {
    let mut out = Map::new();
    out.insert("name".into(), json!(metric.name));
    out.insert("type".into(), json!(metric.kind));
    out.insert("unit".into(), json!(metric.unit));
    if let Some(temporality) = metric.temporality {
        out.insert("temporality".into(), json!(temporality));
    }
    if !metric.description.is_empty() {
        out.insert(
            "description".into(),
            json!(prefix(&metric.description, 160)),
        );
    }
    out.insert("labels".into(), json!(metric.labels));
    out.insert("services".into(), json!(metric.services));
    if let Some((at, precision)) = metric.last_seen {
        let (text, name) = match precision {
            Precision::Point => (at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(), "point"),
            Precision::Hour => (at.format("%Y-%m-%dT%H:%M:%SZ").to_string(), "hour"),
        };
        out.insert("last_seen".into(), json!(text));
        out.insert("last_seen_precision".into(), json!(name));
    }
    Value::Object(out)
}

/// `_page_of`: one page of the items, and `total`, `page`, `pages` and `next_page`.
fn page_of<T: Clone>(items: &[T], page: i64, page_size: i64) -> (Vec<T>, Map<String, Value>) {
    let total = items.len() as i64;
    let pages = ((total + page_size - 1) / page_size).max(1);
    let page = page.max(1).min(pages);
    let start = ((page - 1) * page_size) as usize;
    let shown: Vec<T> = items
        .iter()
        .skip(start)
        .take(page_size as usize)
        .cloned()
        .collect();
    let mut info = Map::new();
    info.insert("total".into(), json!(total));
    info.insert("page".into(), json!(page));
    info.insert("pages".into(), json!(pages));
    if page < pages {
        info.insert("next_page".into(), json!(page + 1));
    }
    (shown, info)
}

/// `with_known_keys`: the snapshot plus every key the 7-day sample saw that its own sample missed,
/// marked unsampled, but a key `scope` holds back. Without keys (their read failed) the snapshot is
/// unchanged.
pub(super) fn with_known_keys(
    snap: &SignalSnapshot,
    known: Option<&KnownFields>,
    scope: &ReadScope,
) -> SignalSnapshot {
    let Some(keys) = known else {
        return snap.clone();
    };
    let listed: BTreeSet<&str> = snap.fields.iter().map(|f| f.name.as_str()).collect();
    let unsampled = |name: String, source: Source| CatalogField {
        name,
        source,
        kind: String::new(),
        rows: 0,
        top_values: Vec::new(),
        unit: None,
        sampled: false,
        sampled_rows: None,
    };
    let mut resource_keys: BTreeSet<String> = keys.resource.clone();
    // One field, as the resolver reads it.
    if ENVIRONMENT_KEYS
        .iter()
        .any(|key| resource_keys.contains(*key))
    {
        resource_keys.extend(ENVIRONMENT_KEYS.iter().map(|key| key.to_string()));
    }
    let mut extra: Vec<CatalogField> = keys
        .attributes
        .iter()
        .filter(|key| !is_hidden(key) && !scope.hides(key))
        .map(|key| unsampled(attribute_name(snap.signal, key), Source::Attribute))
        .chain(
            resource_keys
                .iter()
                .filter(|key| !is_hidden(key) && !scope.hides(key))
                .map(|key| unsampled(format!("resource.{key}"), Source::Resource)),
        )
        .filter(|field| !listed.contains(field.name.as_str()))
        .collect();
    if extra.is_empty() {
        return snap.clone();
    }
    extra.sort_by(|a, b| a.name.cmp(&b.name));
    let mut merged = snap.clone();
    merged.fields.extend(extra);
    merged
}

/// `_with_discovery_notice`: `out` plus `discovery_notice` when a part of it hit a ClickHouse
/// limit, each part once, in order.
pub(super) fn with_discovery_notice(
    mut out: Map<String, Value>,
    failures: &[Failure],
) -> Map<String, Value> {
    if !failures.is_empty() {
        let unique: BTreeSet<&Failure> = failures.iter().collect();
        let parts: Vec<Value> = unique
            .into_iter()
            .map(|f| json!({"signal": f.signal, "part": f.part, "reason": f.reason}))
            .collect();
        out.insert(
            "discovery_notice".into(),
            json!({"partial": true, "failed_parts": parts}),
        );
    }
    out
}

/// Whether a value of the answer is empty or absent, as Python reads `out.get(key)`.
fn falsy(out: &Map<String, Value>, key: &str) -> bool {
    match out.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Bool(b)) => !b,
        Some(Value::Object(o)) => o.is_empty(),
    }
}

/// `describe_snapshot`: one ranked page of a signal's listing.
pub(super) fn describe_snapshot(
    snap: &SignalSnapshot,
    search: Option<&str>,
    page: i64,
    page_size: i64,
) -> Map<String, Value> {
    let page_size = page_size.clamp(1, MAX_PAGE_SIZE);
    let terms = search_terms(search);
    let search = search.filter(|s| !s.is_empty());
    let mut out = Map::new();
    out.insert("signal".into(), json!(snap.signal.as_str()));
    out.insert("lookback".into(), json!(snap.lookback.as_str()));
    if let Some(service) = snap.service.as_deref().filter(|s| !s.is_empty()) {
        out.insert("service".into(), json!(service));
    }
    if let Some(search) = search {
        out.insert("search".into(), json!(search));
    }
    let mut services = snap.services.clone();
    if !terms.is_empty() {
        services = rank(
            &services,
            &terms,
            |s| s.0.clone(),
            |_| String::new(),
            |s| s.1,
            |_| true,
        );
    }
    let everything: Vec<String> = if snap.signal == Signal::Metrics {
        let metrics = rank(
            &snap.metrics,
            &terms,
            |m| m.name.clone(),
            |m| {
                let mut parts = vec![m.description.clone()];
                parts.extend(m.labels.iter().cloned());
                parts.extend(m.services.iter().cloned());
                parts.push(m.unit.clone());
                parts.join(" ")
            },
            |m| m.points,
            |_| true,
        );
        let (shown, info) = page_of(&metrics, page, page_size);
        if info["page"] == json!(1) && (!services.is_empty() || terms.is_empty()) {
            let names: Vec<&str> = services
                .iter()
                .take(SERVICES_SHOWN)
                .map(|(name, _)| name.as_str())
                .collect();
            out.insert("services".into(), json!(names));
        }
        out.insert(
            "metrics".into(),
            Value::Array(shown.iter().map(metric_json).collect()),
        );
        out.extend(info);
        snap.metrics.iter().map(|m| m.name.clone()).collect()
    } else {
        let mut standard = snap.standard.clone();
        if !terms.is_empty() {
            standard = rank(
                &standard,
                &terms,
                |f| f.name.clone(),
                |f| {
                    let mut parts = vec![f.kind.clone()];
                    parts.extend(f.top_values.iter().cloned());
                    parts.join(" ")
                },
                |f| f.rows,
                |_| true,
            );
        }
        let fields = rank(
            &snap.fields,
            &terms,
            |f| f.name.clone(),
            |f| f.top_values.join(" "),
            |f| f.rows,
            |f| f.sampled,
        );
        let (shown, info) = page_of(&fields, page, page_size);
        if info["page"] == json!(1) {
            if !services.is_empty() || terms.is_empty() {
                let listed: Vec<Value> = services
                    .iter()
                    .take(SERVICES_SHOWN)
                    .map(|(name, rows)| json!({"name": name, "rows": rows}))
                    .collect();
                out.insert("services".into(), Value::Array(listed));
            }
            if !standard.is_empty() {
                out.insert(
                    "standard_fields".into(),
                    Value::Array(
                        standard
                            .iter()
                            .map(|f| field_json(f, snap.sampled_rows))
                            .collect(),
                    ),
                );
            }
        }
        out.insert("sampled_rows".into(), json!(snap.sampled_rows));
        out.insert(
            "fields".into(),
            Value::Array(
                shown
                    .iter()
                    .map(|f| field_json(f, snap.sampled_rows))
                    .collect(),
            ),
        );
        out.extend(info);
        // Close names come from the standard and sampled fields and at most KEY_LIMIT unsampled ones.
        let unsampled = snap
            .fields
            .iter()
            .filter(|f| !f.sampled)
            .take(KEY_LIMIT as usize)
            .map(|f| f.name.clone());
        snap.standard
            .iter()
            .chain(&snap.fields)
            .filter(|f| f.sampled)
            .map(|f| f.name.clone())
            .chain(unsampled)
            .collect()
    };
    let total = out["total"].as_i64().unwrap_or(0);
    let mut hints: Vec<String> = Vec::new();
    if !terms.is_empty() && total == 0 && falsy(&out, "standard_fields") && falsy(&out, "services")
    {
        let close = did_you_mean(search.unwrap_or(""), &everything);
        if !close.is_empty() {
            out.insert("did_you_mean".into(), json!(close));
        }
        hints.push(format!(
            "Nothing matched {}. Try other words, another signal, or a longer lookback.",
            str_repr(search.unwrap_or(""))
        ));
    } else if !falsy(&out, "next_page") {
        let what = if snap.signal == Signal::Metrics {
            "metrics"
        } else {
            "fields"
        };
        hints.push(format!(
            "{total} {what}{}; this is page {} of {}. {}",
            if terms.is_empty() { "" } else { " match" },
            out["page"],
            out["pages"],
            if terms.is_empty() {
                "Narrow with search (words from the name or a value) or pass page."
            } else {
                "Pass page for more."
            }
        ));
    }
    if snap.keys_capped {
        hints.push(format!(
            "Values are sampled for the {KEY_LIMIT} most common keys."
        ));
    }
    let any_unsampled = out
        .get("fields")
        .and_then(Value::as_array)
        .is_some_and(|fields| {
            fields
                .iter()
                .any(|f| f.get("sampled") == Some(&Value::Bool(false)))
        });
    if any_unsampled {
        hints.push(
            "A field with sampled: false was seen in the last 7 days but not in the sampled rows, so it may \
             have no rows in this lookback: pass field for its values, or service to sample one service."
                .into(),
        );
    }
    if snap.sampled_rows == 0 && snap.signal != Signal::Metrics && snap.failures.is_empty() {
        let service = match snap.service.as_deref().filter(|s| !s.is_empty()) {
            Some(service) => format!(" for service {}", str_repr(service)),
            None => String::new(),
        };
        hints.push(format!(
            "No {} in the last {}{service}. Try a longer lookback or another signal; the data may not exist.",
            snap.signal.as_str(),
            snap.lookback.as_str()
        ));
    }
    if snap.signal == Signal::Metrics && snap.metrics.is_empty() && snap.failures.is_empty() {
        hints.push(format!(
            "No metrics in the last {}. Try a longer lookback; the data may not exist.",
            snap.lookback.as_str()
        ));
    }
    if !snap.failures.is_empty() {
        hints.push(
            "Part of this listing hit a ClickHouse limit and is left out (discovery_notice): pass service to \
             sample one service, or field for one field's values."
                .into(),
        );
    }
    if !hints.is_empty() {
        out.insert("hint".into(), json!(hints.join(" ")));
    }
    with_discovery_notice(out, &snap.failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_fields_are_the_language_s_own_in_its_order() {
        for signal in [Signal::Traces, Signal::Logs, Signal::Metrics] {
            for (name, _, _) in standard(signal) {
                let field = struct_ql::fields::resolve(signal, name).unwrap();
                assert_ne!(
                    field.kind,
                    struct_ql::fields::FieldKind::Attribute,
                    "{name} is not a standard field of {}",
                    signal.as_str()
                );
            }
        }
        assert_eq!(standard(Signal::Traces).len(), 13);
        assert_eq!(standard(Signal::Logs).len(), 12);
    }

    #[test]
    fn pages_hold_their_items_and_say_what_follows() {
        let items: Vec<i32> = (0..12).collect();
        let (shown, info) = page_of(&items, 2, 5);
        assert_eq!(shown, [5, 6, 7, 8, 9]);
        assert_eq!(
            Value::Object(info),
            json!({"total": 12, "page": 2, "pages": 3, "next_page": 3})
        );
        let (shown, info) = page_of(&items, 99, 5);
        assert_eq!(shown, [10, 11]);
        assert_eq!(info["page"], json!(3));
        let (shown, info) = page_of::<i32>(&[], 1, 25);
        assert!(shown.is_empty());
        assert_eq!(
            Value::Object(info),
            json!({"total": 0, "page": 1, "pages": 1})
        );
    }
}
