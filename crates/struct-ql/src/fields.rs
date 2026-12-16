//! Resolve condition field names to columns of the telemetry views.
//!
//! [`resolve`] is `resolve(signal, name)` without a catalog (`known=None`), as evaluation calls it:
//! any attribute key resolves. [`resolve_known`] is validation's, with the keys that exist
//! ([`KnownNames`]): an unknown or hidden key is refused with a did-you-mean.

use crate::contract::Signal;
use crate::errors::ConditionError;

/// `fields.FieldKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    String,
    Number,
    Kind,
    Status,
    Time,
    Attribute,
    Set,
}

/// `fields.Field`: how to read a field in SQL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// A String expression.
    pub sql: String,
    pub kind: FieldKind,
    /// A Float64 expression (`NULL` when the field isn't numeric).
    pub num_sql: String,
    pub unit: &'static str,
    /// What `EXISTS` tests for an aliased or materialized attribute; None: the one map key in `sql`.
    pub present_sql: Option<String>,
}

fn field(sql: &str, kind: FieldKind, num_sql: &str) -> Field {
    Field {
        sql: sql.to_string(),
        kind,
        num_sql: num_sql.to_string(),
        unit: "1",
        present_sql: None,
    }
}

/// `fields.ROW_HASH`: a log row's id.
pub const ROW_HASH: &str = "lower(hex(cityHash64(Timestamp, TraceId, SpanId, TraceFlags, SeverityText, SeverityNumber, ServiceName, Body, EventName, \
ResourceSchemaUrl, toString(mapSort(ResourceAttributes)), ScopeSchemaUrl, ScopeName, ScopeVersion, \
toString(mapSort(ScopeAttributes)), toString(mapSort(LogAttributes)))))";

/// `fields.OBSERVATION_ID`.
pub const OBSERVATION_ID: &str = "struct.observation.id";

/// `fields.VIEWS`: the view a signal's events are read from.
pub fn view(signal: Signal) -> &'static str {
    match signal {
        Signal::Traces => "traces",
        Signal::Logs => "logs",
        Signal::Metrics => "metrics",
    }
}

/// `fields.ATTR_MAP`.
pub fn attr_map(signal: Signal) -> &'static str {
    match signal {
        Signal::Traces => "SpanAttributes",
        Signal::Logs => "LogAttributes",
        Signal::Metrics => "Attributes",
    }
}

/// `fields.log_time_bounds`: the `TimestampTime` bounds a logs read needs beside its `Timestamp` bounds.
pub fn log_time_bounds(start: Option<&str>, end: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(s) = start {
        out.push(format!("TimestampTime >= toDateTime({s})"));
    }
    if let Some(e) = end {
        out.push(format!("TimestampTime <= toDateTime({e})"));
    }
    out
}

/// `fields.observation_ids_sql`.
pub fn observation_ids_sql(attributes: &str) -> String {
    format!(
        "arrayFilter(x -> x != '', arrayMap(x -> JSONExtractString(x, 'observation_id'), JSONExtractArrayRaw({attributes}['struct.capture.refs'])))"
    )
}

/// `fields.STANDARD`: the standard fields of a signal.
pub(crate) fn standard(signal: Signal, name: &str) -> Option<Field> {
    use FieldKind::{Kind, Number, Set, Status, String as Str, Time};
    let common = |name: &str| -> Option<Field> {
        Some(match name {
            "service.name" => field("ServiceName", Str, "toFloat64OrNull(ServiceName)"),
            "scope.name" => field("ScopeName", Str, "NULL"),
            "scope.version" => field("ScopeVersion", Str, "NULL"),
            _ => return None,
        })
    };
    match signal {
        Signal::Traces => common(name).or_else(|| {
            Some(match name {
                "span.name" => field("SpanName", Str, "toFloat64OrNull(SpanName)"),
                "kind" => field("SpanKind", Kind, "NULL"),
                "status" => field("StatusCode", Status, "NULL"),
                "duration" => Field {
                    unit: "ms",
                    ..field("toString(DurationMs)", Number, "toFloat64(DurationMs)")
                },
                "status.message" => field("StatusMessage", Str, "NULL"),
                "trace_id" => field("TraceId", Str, "NULL"),
                "span_id" => field("SpanId", Str, "NULL"),
                "parent_span_id" => field("ParentSpanId", Str, "NULL"),
                "timestamp" => Field {
                    unit: "s",
                    ..field(
                        "toString(Timestamp)",
                        Time,
                        "toUnixTimestamp64Micro(Timestamp) / 1e6",
                    )
                },
                OBSERVATION_ID => field(&observation_ids_sql("SpanAttributes"), Set, "NULL"),
                _ => return None,
            })
        }),
        Signal::Logs => common(name).or_else(|| {
            Some(match name {
                "log.event_name" => field("EventName", Str, "NULL"),
                "severity_text" => field("SeverityText", Str, "NULL"),
                "severity_number" => field(
                    "toString(SeverityNumber)",
                    Number,
                    "toFloat64(SeverityNumber)",
                ),
                "body" => field("Body", Str, "NULL"),
                "trace_id" => field("TraceId", Str, "NULL"),
                "span_id" => field("SpanId", Str, "NULL"),
                "timestamp" => Field {
                    unit: "s",
                    ..field(
                        "toString(Timestamp)",
                        Time,
                        "toUnixTimestamp64Micro(Timestamp) / 1e6",
                    )
                },
                "id" => field(ROW_HASH, Str, "NULL"),
                OBSERVATION_ID => field(&observation_ids_sql("LogAttributes"), Set, "NULL"),
                _ => return None,
            })
        }),
        Signal::Metrics => common(name),
    }
}

/// The names of `fields.STANDARD[signal]`, in its order (each resolves through [`standard`]).
pub(crate) fn standard_names(signal: Signal) -> &'static [&'static str] {
    match signal {
        Signal::Traces => &[
            "service.name",
            "span.name",
            "scope.name",
            "scope.version",
            "kind",
            "status",
            "duration",
            "status.message",
            "trace_id",
            "span_id",
            "parent_span_id",
            "timestamp",
            OBSERVATION_ID,
        ],
        Signal::Logs => &[
            "service.name",
            "log.event_name",
            "severity_text",
            "scope.name",
            "scope.version",
            "severity_number",
            "body",
            "trace_id",
            "span_id",
            "timestamp",
            "id",
            OBSERVATION_ID,
        ],
        Signal::Metrics => &["service.name", "scope.name", "scope.version"],
    }
}

/// `fields.HTTP_STATUS_CODE_KEYS`.
pub const HTTP_STATUS_CODE_KEYS: [&str; 2] = ["http.response.status_code", "http.status_code"];
/// `fields.HTTP_STATUS_CODE_SQL`.
pub const HTTP_STATUS_CODE_SQL: &str =
    "if(notEmpty(SpanAttributes['http.response.status_code']), SpanAttributes['http.response.status_code'], SpanAttributes['http.status_code'])";
const HTTP_STATUS_CODE_PRESENT: &str = "(mapContains(SpanAttributes, 'http.response.status_code') OR mapContains(SpanAttributes, 'http.status_code'))";

/// `fields.ENVIRONMENT_KEYS`.
pub const ENVIRONMENT_KEYS: [&str; 2] = ["deployment.environment.name", "deployment.environment"];
/// `fields.ENVIRONMENT_SQL`.
pub const ENVIRONMENT_SQL: &str =
    "if(notEmpty(ResourceAttributes['deployment.environment.name']), \
ResourceAttributes['deployment.environment.name'], ResourceAttributes['deployment.environment'])";
const ENVIRONMENT_PRESENT_SQL: &str =
    "(mapContains(ResourceAttributes, 'deployment.environment.name') OR mapContains(ResourceAttributes, 'deployment.environment'))";

/// `fields.resource_map_sql`: the resource map as conditions read it, for listings: wherever either
/// environment key is present, both hold the value a condition on either reads.
pub fn resource_map_sql() -> String {
    let either: Vec<String> = ENVIRONMENT_KEYS
        .iter()
        .map(|key| format!("'{key}', {ENVIRONMENT_SQL}"))
        .collect();
    format!(
        "if({ENVIRONMENT_PRESENT_SQL}, mapUpdate(ResourceAttributes, map({})), ResourceAttributes)",
        either.join(", ")
    )
}

/// `fields.attribute_map_sql`: the signal's attribute map as conditions read it, for listings: on
/// traces, wherever either status-code name is present, both hold the value a condition on either
/// reads; other signals' maps as stored.
pub fn attribute_map_sql(signal: Signal) -> String {
    let attr = attr_map(signal);
    if signal != Signal::Traces {
        return attr.to_string();
    }
    let either: Vec<String> = HTTP_STATUS_CODE_KEYS
        .iter()
        .map(|key| format!("'{key}', {HTTP_STATUS_CODE_SQL}"))
        .collect();
    format!(
        "if({HTTP_STATUS_CODE_PRESENT}, mapUpdate({attr}, map({})), {attr})",
        either.join(", ")
    )
}

/// `fields.resolve(signal, name)` without a catalog: a standard field first, then an attribute.
pub fn resolve(signal: Signal, name: &str) -> Result<Field, ConditionError> {
    if let Some(f) = standard(signal, name) {
        return Ok(f);
    }
    let mut key = name;
    if let Some(rest) = name.strip_prefix("attributes.") {
        if rest.is_empty() {
            return Err(ConditionError::new(
                "`attributes.` needs a key",
                "write it like attributes.http.route",
            ));
        }
        key = rest;
    } else if let Some(rest) = name.strip_prefix("resource.") {
        if rest.is_empty() {
            return Err(ConditionError::new(
                "`resource.` needs a key",
                "write it like resource.k8s.pod.name",
            ));
        }
        if ENVIRONMENT_KEYS.contains(&rest) {
            return Ok(Field {
                sql: ENVIRONMENT_SQL.to_string(),
                kind: FieldKind::Attribute,
                num_sql: format!("toFloat64OrNull({ENVIRONMENT_SQL})"),
                unit: "1",
                present_sql: Some(ENVIRONMENT_PRESENT_SQL.to_string()),
            });
        }
        let expr = format!("ResourceAttributes['{}']", esc(rest));
        return Ok(Field {
            num_sql: format!("toFloat64OrNull({expr})"),
            ..field(&expr, FieldKind::Attribute, "")
        });
    }
    if signal == Signal::Traces && HTTP_STATUS_CODE_KEYS.contains(&key) {
        return Ok(Field {
            sql: HTTP_STATUS_CODE_SQL.to_string(),
            kind: FieldKind::Attribute,
            num_sql: format!("toFloat64OrNull({HTTP_STATUS_CODE_SQL})"),
            unit: "1",
            present_sql: Some(HTTP_STATUS_CODE_PRESENT.to_string()),
        });
    }
    let capture_column = match (signal, key) {
        (Signal::Traces, "struct.capture.completion") => Some("CaptureCompletion"),
        (Signal::Logs, "log.record.uid") => Some("CaptureEventId"),
        _ => None,
    };
    if let Some(column) = capture_column {
        return Ok(Field {
            sql: column.to_string(),
            kind: FieldKind::Attribute,
            num_sql: format!("toFloat64OrNull({column})"),
            unit: "1",
            present_sql: Some(format!("mapContains({}, '{key}')", attr_map(signal))),
        });
    }
    let expr = format!("{}['{}']", attr_map(signal), esc(key));
    Ok(Field {
        num_sql: format!("toFloat64OrNull({expr})"),
        ..field(&expr, FieldKind::Attribute, "")
    })
}

/// `fields.HIDDEN_PREFIXES`: attribute keys authors never see.
const HIDDEN_PREFIXES: [&str; 1] = ["fixture."];

/// `fields.is_hidden`: an attribute key authors never see.
pub fn is_hidden(key: &str) -> bool {
    HIDDEN_PREFIXES.iter().any(|p| key.starts_with(p))
}

/// `fields.attribute_surface_name`: the name a document writes for the attribute `key` of
/// `signal`, which [`resolve`] reads back: `attributes.<key>` when the bare key is a standard field
/// or starts with `attributes.` or `resource.`.
pub fn attribute_surface_name(signal: Signal, key: &str) -> String {
    if standard_names(signal).contains(&key)
        || key.starts_with("attributes.")
        || key.starts_with("resource.")
    {
        format!("attributes.{key}")
    } else {
        key.to_string()
    }
}

/// What validation asks about one signal's keys (`fields.KnownFields`): whether a name exists (any
/// of `keys`, the names read as one field), and every known key for a missing name's did-you-mean.
/// A caller can answer or record each question (`contract.catalog_lookups`).
pub trait KnownNames {
    fn has_attribute(&self, keys: &[&str]) -> bool;
    fn has_resource(&self, keys: &[&str]) -> bool;
    fn attributes(&self) -> Vec<String>;
    fn resource(&self) -> Vec<String>;
}

/// The attribute and resource keys that exist for one signal (`fields.KnownFields`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KnownFields {
    pub attributes: std::collections::BTreeSet<String>,
    pub resource: std::collections::BTreeSet<String>,
}

impl KnownFields {
    /// Whether any of `keys` (one name, or the names read as one field) is an attribute key.
    pub fn has_attribute(&self, keys: &[&str]) -> bool {
        keys.iter().any(|key| self.attributes.contains(*key))
    }

    /// Whether any of `keys` is a resource key.
    pub fn has_resource(&self, keys: &[&str]) -> bool {
        keys.iter().any(|key| self.resource.contains(*key))
    }
}

impl KnownNames for KnownFields {
    fn has_attribute(&self, keys: &[&str]) -> bool {
        KnownFields::has_attribute(self, keys)
    }

    fn has_resource(&self, keys: &[&str]) -> bool {
        KnownFields::has_resource(self, keys)
    }

    fn attributes(&self) -> Vec<String> {
        self.attributes.iter().cloned().collect()
    }

    fn resource(&self) -> Vec<String> {
        self.resource.iter().cloned().collect()
    }
}

/// `fields.resolve(signal, name, known)`: [`resolve`], with a catalog. A key `known` doesn't have,
/// or a hidden one (refused only with a catalog, so it is asked about too), is an unknown field
/// with a did-you-mean.
pub fn resolve_known(
    signal: Signal,
    name: &str,
    known: Option<&dyn KnownNames>,
) -> Result<Field, ConditionError> {
    if let Some(f) = standard(signal, name) {
        return Ok(f);
    }
    let Some(known) = known else {
        return resolve(signal, name);
    };
    let hidden = is_hidden(name) || name.starts_with("attributes.fixture.");
    let written = name;
    let mut key = name;
    if let Some(rest) = name.strip_prefix("attributes.") {
        if rest.is_empty() {
            return resolve(signal, name);
        }
        key = rest;
    } else if let Some(rest) = name.strip_prefix("resource.") {
        if rest.is_empty() {
            return resolve(signal, name);
        }
        if ENVIRONMENT_KEYS.contains(&rest) {
            if !known.has_resource(&ENVIRONMENT_KEYS) {
                return Err(unknown(signal, name, known));
            }
            return resolve(signal, name);
        }
        if !known.has_resource(&[rest]) {
            return Err(unknown(signal, name, known));
        }
        return resolve(signal, name);
    }
    if signal == Signal::Traces && HTTP_STATUS_CODE_KEYS.contains(&key) {
        if !known.has_attribute(&HTTP_STATUS_CODE_KEYS) {
            return Err(unknown(signal, written, known));
        }
        return resolve(signal, name);
    }
    // has_attribute first: a hidden key is refused only with a catalog, so it is asked about too.
    let has = known.has_attribute(&[key]);
    if !has || hidden {
        return Err(unknown(signal, written, known));
    }
    resolve(signal, name)
}

/// `fields._unknown`: name the field as written; suggest up to three other fields, each once,
/// matched on its key.
fn unknown(signal: Signal, written: &str, known: &dyn KnownNames) -> ConditionError {
    let mut standard: Vec<String> = standard_names(signal)
        .iter()
        .map(|n| n.to_string())
        .collect();
    standard.sort();
    let mut attributes: Vec<String> = known
        .attributes()
        .into_iter()
        .filter(|k| !is_hidden(k))
        .collect();
    attributes.sort();
    let mut resource: Vec<String> = known
        .resource()
        .into_iter()
        .map(|k| format!("resource.{k}"))
        .collect();
    resource.sort();
    let mut candidates: Vec<String> = Vec::new();
    for c in standard.into_iter().chain(attributes).chain(resource) {
        if c != written && !candidates.contains(&c) {
            candidates.push(c);
        }
    }
    let word = written.strip_prefix("attributes.").unwrap_or(written);
    let close = crate::validate::close_matches(word, &candidates, 3, 0.5);
    let hint = if close.is_empty() {
        String::new()
    } else {
        let listed: Vec<String> = close.iter().map(|c| crate::pyfmt::str_repr(c)).collect();
        format!("did you mean {}? ", listed.join(", "))
    };
    ConditionError::new(
        format!(
            "unknown field {} for {}",
            crate::pyfmt::str_repr(written),
            signal.as_str()
        ),
        format!("{hint}Use describe_telemetry to list the fields that exist; never guess a name"),
    )
}

/// `fields._esc`.
fn esc(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

/// `fields.KIND_VALUES`.
pub const KIND_VALUES: [(&str, &str); 6] = [
    ("server", "Server"),
    ("client", "Client"),
    ("internal", "Internal"),
    ("producer", "Producer"),
    ("consumer", "Consumer"),
    ("unspecified", "Unspecified"),
];
/// `fields.STATUS_VALUES`.
pub const STATUS_VALUES: [(&str, &str); 3] = [("error", "Error"), ("ok", "Ok"), ("unset", "Unset")];

/// `fields.enum_value` for a text value: surface enum values (`server`, `error`) to stored ones
/// (`Server`, `Error`); any other value as it is.
pub fn enum_text(field: &Field, value: &str) -> String {
    let table: &[(&str, &str)] = match field.kind {
        FieldKind::Kind => &KIND_VALUES,
        FieldKind::Status => &STATUS_VALUES,
        _ => return value.to_string(),
    };
    let prefix = if field.kind == FieldKind::Kind {
        "span_kind_"
    } else {
        "status_code_"
    };
    let lower = value.to_lowercase();
    let v = lower.strip_prefix(prefix).unwrap_or(&lower);
    table
        .iter()
        .find(|(surface, _)| *surface == v)
        .map_or_else(|| value.to_string(), |(_, stored)| (*stored).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_like_python() {
        let f = resolve(Signal::Traces, "http.route").unwrap();
        assert_eq!(
            (f.sql.as_str(), f.num_sql.as_str()),
            (
                "SpanAttributes['http.route']",
                "toFloat64OrNull(SpanAttributes['http.route'])"
            )
        );
        assert_eq!(
            resolve(Signal::Traces, "attributes.duration").unwrap().sql,
            "SpanAttributes['duration']"
        );
        assert_eq!(resolve(Signal::Traces, "duration").unwrap().unit, "ms");
        assert_eq!(
            resolve(Signal::Logs, "resource.it's").unwrap().sql,
            "ResourceAttributes['it\\'s']"
        );
        assert_eq!(
            resolve(Signal::Traces, "attributes.http.status_code")
                .unwrap()
                .sql,
            HTTP_STATUS_CODE_SQL
        );
        assert_eq!(
            resolve(Signal::Logs, "http.status_code").unwrap().sql,
            "LogAttributes['http.status_code']"
        );
        assert!(resolve(Signal::Traces, "attributes.").is_err());
        let kind = resolve(Signal::Traces, "kind").unwrap();
        assert_eq!(enum_text(&kind, "SPAN_KIND_SERVER"), "Server");
        assert_eq!(enum_text(&kind, "weird"), "weird");
    }

    #[test]
    fn standard_names_resolve_in_python_s_order() {
        for signal in [Signal::Traces, Signal::Logs, Signal::Metrics] {
            for name in standard_names(signal) {
                assert!(standard(signal, name).is_some(), "{name}");
            }
        }
        let kinds: Vec<FieldKind> = standard_names(Signal::Logs)
            .iter()
            .filter_map(|n| standard(Signal::Logs, n))
            .map(|f| f.kind)
            .collect();
        use FieldKind::{Number, Set, String as Str, Time};
        assert_eq!(
            kinds,
            [Str, Str, Str, Str, Str, Number, Str, Str, Str, Time, Str, Set]
        );
        assert_eq!(standard_names(Signal::Traces).len(), 13);
    }

    #[test]
    fn listing_maps_read_as_python_s() {
        // fields.attribute_map_sql('traces') and resource_map_sql(), as Python writes them.
        assert_eq!(
            attribute_map_sql(Signal::Traces),
            "if((mapContains(SpanAttributes, 'http.response.status_code') OR mapContains(SpanAttributes, 'http.status_code')), mapUpdate(SpanAttributes, map('http.response.status_code', if(notEmpty(SpanAttributes['http.response.status_code']), SpanAttributes['http.response.status_code'], SpanAttributes['http.status_code']), 'http.status_code', if(notEmpty(SpanAttributes['http.response.status_code']), SpanAttributes['http.response.status_code'], SpanAttributes['http.status_code']))), SpanAttributes)"
        );
        assert_eq!(attribute_map_sql(Signal::Logs), "LogAttributes");
        assert_eq!(attribute_map_sql(Signal::Metrics), "Attributes");
        assert_eq!(
            resource_map_sql(),
            "if((mapContains(ResourceAttributes, 'deployment.environment.name') OR mapContains(ResourceAttributes, 'deployment.environment')), mapUpdate(ResourceAttributes, map('deployment.environment.name', if(notEmpty(ResourceAttributes['deployment.environment.name']), ResourceAttributes['deployment.environment.name'], ResourceAttributes['deployment.environment']), 'deployment.environment', if(notEmpty(ResourceAttributes['deployment.environment.name']), ResourceAttributes['deployment.environment.name'], ResourceAttributes['deployment.environment']))), ResourceAttributes)"
        );
    }
}
