//! Traces and logs: a signal's listing (`ConditionCatalog._event_read`) and one field's detail
//! (`_field_read`), over today's rows and, with encodings of the signal, its typed Observation rows
//! under `UNION ALL` ([`super::typed`]).

use serde_json::{json, Map, Value};
use struct_ql::compile::decode::hidden;
use struct_ql::compile::observation::{ObservationCatalog, CAPTURE_METADATA};
use struct_ql::compile::sql::{group_exprs, FieldResolver};
use struct_ql::contract::Signal;
use struct_ql::errors::Fail;
use struct_ql::fields::{
    attribute_map_sql, log_time_bounds, resolve, resource_map_sql, FieldKind, KIND_VALUES,
    STATUS_VALUES,
};
use struct_ql::pyfmt::str_repr;
use struct_ql::scope::ReadScope;
use struct_ql::{ParamValue, RowValue};

use super::render::{float, standard, standard_names, with_discovery_notice};
use super::typed::{typed_source, with_branch};
use super::{
    attribute_name, cut_sql, int, items, text, text_of, truthy, CatalogError, CatalogField,
    Discovery, Failure, Lookback, Params, SignalSnapshot, Source, DETAIL_VALUES, KEY_LIMIT,
    SAMPLE_ROWS, SINCE, TOP_VALUES,
};
use crate::store::telemetry::known::is_hidden;
use crate::store::telemetry::TelemetryReader;

/// The signal's view and its attribute map.
fn view_of(signal: Signal) -> (&'static str, &'static str) {
    match signal {
        Signal::Logs => ("logs", "LogAttributes"),
        _ => ("traces", "SpanAttributes"),
    }
}

/// `_event_where`: the lookback (and service) a read keeps; a logs read also bounds
/// `TimestampTime`, unless `time_key` is false (a log attribute's detail).
fn event_where(signal: Signal, service: bool, time_key: bool) -> String {
    let mut parts = vec![format!("Timestamp >= {SINCE}")];
    if signal == Signal::Logs && time_key {
        parts.extend(log_time_bounds(Some(SINCE), None));
    }
    if service {
        parts.push("ServiceName = {service:String}".into());
    }
    parts.join(" AND ")
}

/// A stored value back to its surface name (`Server` reads `server`).
fn surface(table: &[(&str, &str)], stored: &str) -> String {
    table
        .iter()
        .find(|(_, s)| *s == stored)
        .map_or_else(|| stored.to_string(), |(surface, _)| (*surface).to_string())
}

fn collect(failures: &mut Vec<Failure>, failure: Option<Failure>) {
    failures.extend(failure);
}

/// A read's parameters with a typed branch's added after them.
fn with_params(params: &Params, extra: Vec<(String, ParamValue)>) -> Params {
    let mut out = params.clone();
    for (name, value) in extra {
        out.set(&name, value);
    }
    out
}

/// The typed columns a branch projects: the same columns whatever the resolver.
type Columns<'a> = &'a dyn Fn(FieldResolver) -> Result<Vec<String>, Fail>;

/// `_event_read`: a traces or logs listing. Its services are counted over the whole lookback; its
/// standard fields and keys come from the first rows of the last 24 hours (or of the lookback when
/// those hold nothing), each read on one thread.
pub(super) async fn event_snapshot(
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    signal: Signal,
    lookback: Lookback,
    service: Option<&str>,
    observations: Option<&ObservationCatalog>,
) -> Result<SignalSnapshot, CatalogError> {
    let (view, _) = view_of(signal);
    let where_ = event_where(signal, service.is_some(), true);
    let mut params = Params::new();
    params.int("lookback", lookback.seconds());
    params.int("sample", SAMPLE_ROWS);
    params.int("keys", KEY_LIMIT);
    if let Some(service) = service {
        params.text("service", service);
    }
    // `SELECT today FROM view WHERE where`, and the same columns of the typed rows under UNION ALL.
    let rows_of = |today: &str, typed: Columns, prefix: &str| {
        Ok::<_, CatalogError>(with_branch(
            format!("SELECT {today} FROM {view} WHERE {where_}"),
            typed_source(observations, scope, signal, service, typed, prefix)?,
        ))
    };
    let keys = |column: String| {
        // sample_rows: this map's own sample size (a count of the same rows, read without the maps).
        let one = |_: FieldResolver| Ok(vec!["1 AS one".to_string()]);
        let (counted, counted_params) = rows_of("1 AS one", &one, "c")?;
        let mapped_column = format!("{column} AS m");
        let map = |_: FieldResolver| Ok(vec![mapped_column.clone()]);
        let (mapped, mapped_params) = rows_of(&mapped_column, &map, "m")?;
        let sql = format!(
            "SELECT k, count() AS rows, any(sample_rows) AS sample_rows, topK({TOP_VALUES})({}) AS top, \
             min(v = '' OR isNotNull(toFloat64OrNull(v))) AS numeric \
             FROM (SELECT m, (SELECT count() FROM (SELECT one FROM ({counted}) LIMIT {{sample:UInt32}})) AS sample_rows \
             FROM ({mapped}) LIMIT {{sample:UInt32}}) \
             ARRAY JOIN mapKeys(m) AS k, mapValues(m) AS v GROUP BY k ORDER BY rows DESC, k LIMIT {{keys:UInt32}}",
            cut_sql("v")
        );
        let mut extra = counted_params;
        extra.extend(mapped_params);
        Ok::<_, CatalogError>((sql, with_params(&params, extra)))
    };
    let columns = if signal == Signal::Traces {
        "SpanName, SpanKind, StatusCode"
    } else {
        "SeverityText, SeverityNumber, EventName"
    };
    let standard_columns = |_: FieldResolver| {
        Ok(columns
            .split(", ")
            .map(str::to_string)
            .collect::<Vec<String>>())
    };
    let (standard_source, standard_params) = rows_of(columns, &standard_columns, "t")?;
    let inner = format!("SELECT {columns} FROM ({standard_source}) LIMIT {{sample:UInt32}}");
    let standard_sql = if signal == Signal::Traces {
        format!(
            "SELECT count() AS sampled, topK(10)({}) AS span_name, topK(5)(SpanKind) AS kind, \
             topK(5)(StatusCode) AS status FROM ({inner})",
            cut_sql("SpanName")
        )
    } else {
        format!(
            "SELECT count() AS sampled, topK(10)(SeverityText) AS severity_text, \
             topK(5)(toString(SeverityNumber)) AS severity_number, topK(10)({}) AS event_name FROM ({inner})",
            cut_sql("EventName")
        )
    };
    let service_column = |resolver: FieldResolver| {
        let mut names = group_exprs(signal, &["service.name".to_string()], resolver)?;
        Ok(vec![format!("{} AS name", names.remove(0))])
    };
    let (services_source, services_params) = rows_of("ServiceName AS name", &service_column, "t")?;
    let services_sql = format!(
        "SELECT name, count() AS rows FROM ({services_source}) GROUP BY name ORDER BY rows DESC, name LIMIT 200"
    );
    let services_params = with_params(&params, services_params);
    let standard_params = with_params(&params, standard_params);
    let (attributes_sql, attributes_params) = keys(attribute_map_sql(signal))?;
    let (resources_sql, resources_params) = keys(resource_map_sql())?;
    let name = signal.as_str();
    // Listed exactly, over the whole lookback: a sample of first rows would drop whole services.
    let (
        (services, services_failure),
        (standard_rows, standard_failure),
        (attrs, attrs_failure),
        (resources, resources_failure),
    ) = tokio::try_join!(
        Discovery::new(services_sql, &services_params, name, "services")
            .whole()
            .read(reader, scope),
        Discovery::new(standard_sql, &standard_params, name, "standard_fields").read(reader, scope),
        Discovery::new(attributes_sql, &attributes_params, name, "attributes").read(reader, scope),
        Discovery::new(resources_sql, &resources_params, name, "resources").read(reader, scope),
    )?;
    let mut failures = Vec::new();
    for failure in [
        services_failure,
        standard_failure,
        attrs_failure,
        resources_failure,
    ] {
        collect(&mut failures, failure);
    }
    let empty = struct_ql::Row::default();
    let row = standard_rows.first().unwrap_or(&empty);
    let sampled = int(row, "sampled");
    let service_list: Vec<(String, i64)> = services
        .iter()
        .filter(|s| truthy(s, "name"))
        .map(|s| (text(s, "name"), int(s, "rows")))
        .collect();
    let values = |column: &str| -> Vec<String> { items(row, column).iter().map(text_of).collect() };
    let mut tops: Vec<(&str, Vec<String>)> = vec![(
        "service.name",
        service_list
            .iter()
            .take(TOP_VALUES)
            .map(|(name, _)| name.clone())
            .collect(),
    )];
    if signal == Signal::Traces {
        tops.push(("span.name", values("span_name")));
        tops.push((
            "kind",
            values("kind")
                .iter()
                .map(|v| surface(&KIND_VALUES, v))
                .collect(),
        ));
        tops.push((
            "status",
            values("status")
                .iter()
                .map(|v| surface(&STATUS_VALUES, v))
                .collect(),
        ));
    } else {
        tops.push(("severity_text", values("severity_text")));
        tops.push(("severity_number", values("severity_number")));
        tops.push((
            "log.event_name",
            values("event_name")
                .into_iter()
                .filter(|v| !v.is_empty())
                .collect(),
        ));
    }
    let standard_fields: Vec<CatalogField> = standard(signal)
        .iter()
        .map(|(name, kind, unit)| CatalogField {
            name: (*name).to_string(),
            source: Source::Standard,
            kind: (*kind).to_string(),
            rows: sampled,
            top_values: tops
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, values)| values.clone())
                .unwrap_or_default(),
            unit: *unit,
            sampled: true,
            sampled_rows: None,
        })
        .collect();
    let mut fields = Vec::new();
    for (resource, rows) in [(false, &attrs), (true, &resources)] {
        for r in rows {
            let key = text(r, "k");
            // Keys authors never see, and every key the scope holds back, as results hold it back.
            if (!resource && is_hidden(&key)) || scope.hides(&key) {
                continue;
            }
            let name = if resource {
                format!("resource.{key}")
            } else {
                attribute_name(signal, &key)
            };
            let top: Vec<String> = items(r, "top")
                .iter()
                .map(text_of)
                .filter(|v| !v.is_empty())
                .collect();
            let kind = if truthy(r, "numeric") && !top.is_empty() {
                "number"
            } else {
                "string"
            };
            fields.push(CatalogField {
                name,
                source: if resource {
                    Source::Resource
                } else {
                    Source::Attribute
                },
                kind: kind.into(),
                rows: int(r, "rows"),
                top_values: top,
                unit: None,
                sampled: true,
                sampled_rows: truthy(r, "sample_rows").then(|| int(r, "sample_rows")),
            });
        }
    }
    Ok(SignalSnapshot {
        signal,
        lookback,
        service: service.map(str::to_string),
        sampled_rows: sampled,
        services: service_list,
        standard: standard_fields,
        fields,
        metrics: Vec::new(),
        keys_capped: attrs.len() as i64 >= KEY_LIMIT || resources.len() as i64 >= KEY_LIMIT,
        failures,
    })
}

/// `name` without `prefix`, when it starts with it (`str.removeprefix`).
fn without<'a>(name: &'a str, prefix: &str) -> &'a str {
    name.strip_prefix(prefix).unwrap_or(name)
}

/// A float column of a statistics row, as the answer writes it.
fn number(value: Option<&RowValue>) -> Value {
    match value {
        None | Some(RowValue::Null) => Value::Null,
        Some(value) => value.py_float().map_or(Value::Null, float),
    }
}

/// `_field_read`: one traces or logs field's top values with counts and numeric spread, from the
/// first rows of the last 24 hours that carry it (or of the lookback when those hold none).
pub(super) async fn field_detail(
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    signal: Signal,
    name: &str,
    lookback: Lookback,
    service: Option<&str>,
    observations: Option<&ObservationCatalog>,
) -> Result<Map<String, Value>, CatalogError> {
    let (view, attr) = view_of(signal);
    let resolved = match resolve(signal, name) {
        Ok(field) => field,
        Err(error) => {
            let mut out = Map::new();
            out.insert("error".into(), json!(error.to_string()));
            return Ok(out);
        }
    };
    if (resolved.kind == FieldKind::Attribute
        && is_hidden(without(without(name, "resource."), "attributes.")))
        || hidden(name, scope)
    {
        let mut out = Map::new();
        out.insert(
            "error".into(),
            json!(format!(
                "no field named {}; use describe_telemetry without field to list the fields",
                str_repr(name)
            )),
        );
        return Ok(out);
    }
    // A log attribute's detail is bounded by Timestamp alone: bounded by TimestampTime, the read of
    // LogAttributes maps went over its memory limit on large data.
    let log_attribute = signal == Signal::Logs
        && resolved.kind == FieldKind::Attribute
        && !name.starts_with("resource.");
    let where_ = event_where(signal, service.is_some(), !log_attribute);
    let mut params = Params::new();
    params.int("lookback", lookback.seconds());
    params.int("sample", SAMPLE_ROWS);
    params.int("top", DETAIL_VALUES);
    if let Some(service) = service {
        params.text("service", service);
    }
    let present = match (&resolved.present_sql, resolved.kind) {
        (Some(present), _) => present.clone(),
        (None, FieldKind::Attribute) => {
            let resource = name.starts_with("resource.");
            let column = if resource { "ResourceAttributes" } else { attr };
            params.text(
                "key",
                if resource {
                    without(name, "resource.")
                } else {
                    without(name, "attributes.")
                },
            );
            format!("mapContains({column}, {{key:String}})")
        }
        _ => "1".to_string(),
    };
    if observations.is_some()
        && CAPTURE_METADATA.contains(&without(name, "attributes."))
        && !standard_names(signal).contains(&name)
    {
        // Typed records hold no text for these: the server rebuilds it for each record it returns.
        let mut out = Map::new();
        out.insert(
            "error".into(),
            json!(format!(
                "{} has no stored values to count on typed Observation records; check it with `{name} EXISTS` \
                 in a query, or select it in a raw query (query_struct_telemetry)",
                str_repr(name)
            )),
        );
        return Ok(out);
    }
    // The value and its presence by the typed resolver: an encoding's field's presence, the resource
    // catalog's map for a resource name, every row for a standard field.
    let typed_columns = |resolver: FieldResolver| {
        let field = resolver(signal, name)?;
        let carried = if present == "1" {
            "1".to_string()
        } else if let Some(present) = &field.present_sql {
            present.clone()
        } else if name.starts_with("resource.") {
            "mapContains(ResourceAttributes, {key:String})".to_string()
        } else {
            "1".to_string()
        };
        Ok(vec![
            format!("{} AS v", field.sql),
            format!("{carried} AS carried"),
        ])
    };
    let today = format!(
        "SELECT {} AS v FROM {view} WHERE {where_} AND {present}",
        resolved.sql
    );
    let (source, extra) =
        match typed_source(observations, scope, signal, service, &typed_columns, "t")? {
            None => (today, Vec::new()),
            Some((branch, extra)) => (
                format!("{today} UNION ALL SELECT v FROM ({branch}) WHERE carried"),
                extra,
            ),
        };
    let params = with_params(&params, extra);
    let values_sql = format!(
        "SELECT {} AS value, count() AS rows FROM (SELECT v FROM ({source}) LIMIT {{sample:UInt32}}) \
         GROUP BY value ORDER BY rows DESC, value LIMIT {{top:UInt32}}",
        cut_sql("v")
    );
    let stats_sql = format!(
        "SELECT count() AS rows, uniq(v) AS distinct, countIf(isNull(toFloat64OrNull(v)) AND v != '') AS text, \
         min(toFloat64OrNull(v)) AS min, quantile(0.5)(toFloat64OrNull(v)) AS p50, \
         quantile(0.95)(toFloat64OrNull(v)) AS p95, max(toFloat64OrNull(v)) AS max \
         FROM (SELECT v FROM ({source}) LIMIT {{sample:UInt32}})"
    );
    let signal_name = signal.as_str();
    let ((values, values_failure), (stats, stats_failure)) = tokio::try_join!(
        Discovery::new(values_sql, &params, signal_name, "field_values").read(reader, scope),
        Discovery::new(stats_sql, &params, signal_name, "field_statistics").read(reader, scope),
    )?;
    let mut failures = Vec::new();
    collect(&mut failures, values_failure);
    collect(&mut failures, stats_failure);
    let empty = struct_ql::Row::default();
    let s = stats.first().unwrap_or(&empty);
    let back: &[(&str, &str)] = match resolved.kind {
        FieldKind::Kind => &KIND_VALUES,
        FieldKind::Status => &STATUS_VALUES,
        _ => &[],
    };
    let rows = int(s, "rows");
    let distinct = int(s, "distinct");
    let mut out = Map::new();
    out.insert("signal".into(), json!(signal_name));
    out.insert("field".into(), json!(name));
    out.insert("lookback".into(), json!(lookback.as_str()));
    out.insert("rows".into(), json!(rows));
    out.insert("distinct_values".into(), json!(distinct));
    out.insert(
        "values".into(),
        Value::Array(
            values
                .iter()
                .map(|v| json!({"value": surface(back, &text(v, "value")), "rows": int(v, "rows")}))
                .collect(),
        ),
    );
    if !resolved.unit.is_empty() && resolved.unit != "1" {
        out.insert("unit".into(), json!(resolved.unit));
    }
    let has_min = !matches!(s.get("min"), None | Some(RowValue::Null));
    if rows != 0 && int(s, "text") == 0 && has_min {
        let mut numeric = Map::new();
        for key in ["min", "p50", "p95", "max"] {
            numeric.insert(key.into(), number(s.get(key)));
        }
        out.insert("numeric".into(), Value::Object(numeric));
        if distinct > DETAIL_VALUES {
            // A continuous number: its spread says more than its commonest values.
            out.remove("values");
        }
    }
    if let Some(service) = service {
        out.insert("service".into(), json!(service));
    }
    if rows == 0 && failures.is_empty() {
        out.insert(
            "hint".into(),
            json!(format!(
                "No {signal_name} rows carry {} in the last {}. Try a longer lookback, or search for the name.",
                str_repr(name),
                lookback.as_str()
            )),
        );
    }
    Ok(with_discovery_notice(out, &failures))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_logs_read_bounds_its_time_key_too() {
        assert_eq!(
            event_where(Signal::Logs, true, true),
            "Timestamp >= now() - toIntervalSecond({lookback:UInt32}) AND TimestampTime >= \
             toDateTime(now() - toIntervalSecond({lookback:UInt32})) AND ServiceName = {service:String}"
        );
        assert_eq!(
            event_where(Signal::Logs, false, false),
            "Timestamp >= now() - toIntervalSecond({lookback:UInt32})"
        );
        assert_eq!(surface(&KIND_VALUES, "Server"), "server");
        assert_eq!(surface(&STATUS_VALUES, "weird"), "weird");
    }
}
