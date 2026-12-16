//! One metric's labels over a window and a filter (`ConditionCatalog.metric_labels`), for Explore's
//! breakdowns, and with `values_of` one label's most common values, for a dashboard variable's
//! picker.
//!
//! Whole hours come from the hourly metric rollup up to its refresh's coverage, read on one thread;
//! a label's distinct values are counted there. The rest of the window's last hour (the hours the
//! rollup has not computed, or the whole tail of a window without rolled-up hours, or of the
//! exponential histogram table the rollup does not hold) is one raw read of keys only, over the
//! first sampled points; older raw points are not read. A label only that read found, or one the
//! rollup counted once that it found too, has `distinct_values: null`. Summary metrics are not read.
//! `values` come from the rollup's hours alone: `null` when no rolled-up hour holds the metric or
//! that read stopped at a limit.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::{json, Map, Value};
use struct_ql::compile::runner::NamedSets;
use struct_ql::compile::sql::{default_resolver, filter_sql, FilterEnv, Params as Compiled};
use struct_ql::contract::Signal;
use struct_ql::errors::{Fail, Refusal};
use struct_ql::fields::{resolve, resource_map_sql};
use struct_ql::scope::ReadScope;
use struct_ql::{Parser, SettingValue, TextParser};

use super::metrics::{
    find_metric, hour_floor, rollup_coverage, rollup_kind, table_for, EXPONENTIAL_TABLE,
    ROLLED_UP_TABLES, ROLLUP_VIEW,
};
use super::{
    attribute_name, int, items, text, text_of, CatalogError, Discovery, Failure, Lookback, Params,
    KEY_LIMIT, SAMPLE_ROWS,
};
use crate::store::telemetry::known::is_hidden;
use crate::store::telemetry::{named_sets, Telemetry, TelemetryReader};
use crate::time::format_datetime;

/// The raw keys read covers only this recent tail of the window.
const LABEL_RAW_TAIL: Duration = Duration::hours(1);
/// `DEFAULT_FIELDS_VALUES`: the most values a picker lists.
const VALUES_LISTED: i64 = 10;

/// What `POST /api/telemetry/metric-labels` asks for.
#[derive(Clone, Debug)]
pub struct MetricLabels {
    pub metric: String,
    pub filter: Option<String>,
    /// The window, `[start, end)`.
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    /// A label as a query names it, whose values to list.
    pub values_of: Option<String>,
    /// The server's clock: a window that starts in the last day finds an unlisted metric there.
    pub now: DateTime<Utc>,
}

/// One label of the answer.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Label {
    pub name: String,
    pub distinct_values: Option<i64>,
}

/// `TelemetryMetricLabelsResponse`, every key written.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelsAnswer {
    pub metric: Option<String>,
    pub labels: Vec<Label>,
    pub values: Option<Vec<String>>,
    pub rolled_up: Option<Value>,
    pub discovery_notice: Option<Value>,
    pub error: Option<String>,
    pub did_you_mean: Option<Vec<String>>,
}

/// The parser every filter shares.
fn parser() -> Arc<dyn Parser> {
    static PARSER: OnceLock<Arc<dyn Parser>> = OnceLock::new();
    PARSER.get_or_init(TextParser::shared).clone()
}

/// The answer's discovery notice, in the response's names (`failedParts`).
fn notice(failures: &[Failure]) -> Option<Value> {
    let unique: std::collections::BTreeSet<&Failure> = failures.iter().collect();
    (!unique.is_empty()).then(|| {
        json!({
            "partial": true,
            "failedParts": unique
                .into_iter()
                .map(|f| json!({"signal": f.signal, "part": f.part, "reason": f.reason}))
                .collect::<Vec<_>>(),
        })
    })
}

/// A detail's refusal (`error`, `did_you_mean`, `discovery_notice`) as the response's keys.
fn refusal_answer(refusal: &Map<String, Value>) -> LabelsAnswer {
    let notice = refusal.get("discovery_notice").map(|n| {
        json!({
            "partial": n.get("partial").cloned().unwrap_or(Value::Bool(true)),
            "failedParts": n.get("failed_parts").cloned().unwrap_or(Value::Array(Vec::new())),
        })
    });
    LabelsAnswer {
        error: refusal
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string),
        did_you_mean: refusal.get("did_you_mean").and_then(|names| {
            names.as_array().map(|names| {
                names
                    .iter()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .collect()
            })
        }),
        discovery_notice: notice,
        ..LabelsAnswer::default()
    }
}

/// The filter's SQL over metric points and its `f0`, `f1`, ... parameters. Named-set members
/// are resolved from the telemetry's for `now`'s UTC date ([`named_sets`]).
fn compiled_filter(
    telemetry: &Telemetry,
    filter: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(String, Compiled), CatalogError> {
    let compiled = Compiled::with_prefix("f");
    let parser = parser();
    let members = NamedSets {
        members: named_sets::read_by(telemetry.named_sets(), filter, now, &*parser)
            .map_err(CatalogError::NotBuilt)?,
    };
    let named_sets = |name: &str| members.lookup(name);
    let env = FilterEnv {
        named_sets: &named_sets,
        resolver: &default_resolver,
        semijoins: None,
        parser: parser.as_ref(),
    };
    match filter_sql(filter, Signal::Metrics, &compiled, &env) {
        Ok(sql) => Ok((sql, compiled)),
        Err(Fail::Condition(error)) => Err(CatalogError::Condition(named_sets::presented_error(
            telemetry.named_sets(),
            error,
        ))),
        // In the words of the query route's 501 for the same refusal (`query::unbuilt`).
        Err(Fail::Refused(Refusal::NoTree { what, text })) => Err(CatalogError::NotBuilt(format!(
            "reading this {what} as the hosted API does: {text}"
        ))),
        Err(Fail::Refused(Refusal::Unsupported { feature })) => {
            Err(CatalogError::NotBuilt(feature))
        }
        // Any other refusal, in the query language's own words.
        Err(Fail::Refused(refusal)) => Err(CatalogError::NotBuilt(format!(
            "reading this filter ({refusal})"
        ))),
        Err(Fail::QueryFailed(text)) => Err(CatalogError::NotBuilt(text)),
    }
}

/// `_seconds_text`: a UTC time as ClickHouse's `toDateTime64(…, 9, 'UTC')` reads it.
fn seconds_text(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

/// `_rolled_up_table`: the raw table of a metric the rollup holds in the window's whole hours,
/// from its own rows; `None` when it has no rows of it there, has it under more than one type, or a
/// read hits a limit. A histogram the rollup holds is exponential when that table has the name in
/// the window too.
async fn rolled_up_table(
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    params: &Params,
) -> Result<Option<&'static str>, CatalogError> {
    let one_thread = || vec![("max_threads", SettingValue::Int(1))];
    let (rows, failure) = Discovery::new(
        format!(
            "SELECT DISTINCT MetricType AS rolled_type FROM {ROLLUP_VIEW} WHERE MetricName = {{metric:String}} \
             AND Hour >= toDateTime({{first_hour:String}}, 'UTC') AND Hour < toDateTime({{until:String}}, 'UTC') LIMIT 2"
        ),
        params,
        "metrics",
        "rollup.type",
    )
    .whole()
    .settings(one_thread())
    .read(reader, scope)
    .await?;
    let kinds: std::collections::BTreeSet<String> =
        rows.iter().map(|row| text(row, "rolled_type")).collect();
    let table = ROLLED_UP_TABLES
        .iter()
        .find(|(_, kind)| kinds.len() == 1 && kinds.contains(*kind))
        .map(|(table, _)| *table);
    if failure.is_some() {
        return Ok(None);
    }
    if table != Some("metrics_histogram") {
        return Ok(table);
    }
    let (rows, failure) = Discovery::new(
        format!(
            "SELECT 1 AS exponential FROM {EXPONENTIAL_TABLE} WHERE MetricName = {{metric:String}} \
             AND TimeUnix >= toDateTime64({{start:String}}, 9, 'UTC') AND TimeUnix < toDateTime64({{end:String}}, 9, 'UTC') LIMIT 1"
        ),
        params,
        "metrics",
        format!("{EXPONENTIAL_TABLE}.type"),
    )
    .whole()
    .settings(one_thread())
    .read(reader, scope)
    .await?;
    if failure.is_some() {
        return Ok(None);
    }
    Ok(Some(if rows.is_empty() {
        "metrics_histogram"
    } else {
        EXPONENTIAL_TABLE
    }))
}

/// `ConditionCatalog.metric_labels`.
pub async fn metric_labels(
    telemetry: &Telemetry,
    request: &MetricLabels,
) -> Result<LabelsAnswer, CatalogError> {
    let reader = telemetry.reader.as_ref();
    let scope = telemetry.scope();
    let catalog = telemetry.catalog();
    let (where_, compiled) = compiled_filter(telemetry, request.filter.as_deref(), request.now)?;
    let (start, end) = (request.start, request.end);
    let mut failures: Vec<Failure> = Vec::new();
    let covered = rollup_coverage(reader, scope, &mut failures).await?;
    let first_hour = if hour_floor(start) < start {
        hour_floor(start) + Duration::hours(1)
    } else {
        hour_floor(start)
    };
    let until = covered.map(|covered| covered.min(hour_floor(end)));
    let mut params = Params::new();
    for (name, value) in compiled.into_values() {
        params.set(&name, value);
    }
    params.text("metric", request.metric.clone());
    params.text("start", seconds_text(start));
    params.text("end", seconds_text(end));
    params.int("lookback", 0);
    params.int("sample", SAMPLE_ROWS);
    params.int("keys", KEY_LIMIT);
    if let Some(until) = until.filter(|until| first_hour < *until) {
        params.text(
            "first_hour",
            first_hour.format("%Y-%m-%d %H:%M:%S").to_string(),
        );
        params.text("until", until.format("%Y-%m-%d %H:%M:%S").to_string());
    }
    let in_hours = params.has("until");
    let held = if in_hours {
        rolled_up_table(reader, scope, &params).await?
    } else {
        None
    };
    let table = match held {
        Some(table) => table,
        None => {
            let recent = start >= request.now - Duration::seconds(super::RECENT_SECONDS);
            let lookback = if recent {
                Lookback::Day
            } else {
                Lookback::Week
            };
            let found =
                find_metric(reader, catalog, scope, &request.metric, lookback, None).await?;
            match (&found.metric, &found.refusal) {
                (Some(metric), None) => table_for(metric),
                (_, refusal) => {
                    return Ok(refusal.as_ref().map(refusal_answer).unwrap_or_default());
                }
            }
        }
    };
    let rolled = in_hours && rollup_kind(table).is_some();
    let resources = resource_map_sql();
    let pairs = format!(
        "arrayConcat(arrayMap(k -> ('a', k), mapKeys(Attributes)), arrayMap(k -> ('r', k), mapKeys({resources})), [('s', 'service.name')])"
    );
    if let Some(kind) = rollup_kind(table).filter(|_| rolled) {
        params.text("kind", kind);
    }
    let tail = start.max(end - LABEL_RAW_TAIL);
    params.text("tail", seconds_text(tail));
    let mut point_time = "TimeUnix >= toDateTime64({tail:String}, 9, 'UTC') AND TimeUnix < toDateTime64({end:String}, 9, 'UTC')".to_string();
    if rolled {
        // A whole hour fits the window, so its tail starts at or after the first rolled-up hour.
        point_time = match until {
            Some(until) if until < end => {
                format!("{point_time} AND TimeUnix >= toDateTime64({{until:String}}, 9, 'UTC')")
            }
            _ => String::new(),
        };
    }
    let listed = request.values_of.is_some() && rolled && held.is_some();
    let values_sql = match (&request.values_of, listed) {
        (Some(label), true) => {
            params.int("top", VALUES_LISTED);
            let field = resolve(Signal::Metrics, label).map_err(CatalogError::Condition)?;
            Some(format!(
                "SELECT toString({}) AS value, sum(Samples) AS points FROM {ROLLUP_VIEW} \
                 WHERE MetricName = {{metric:String}} AND MetricType = {{kind:String}} \
                 AND Hour >= toDateTime({{first_hour:String}}, 'UTC') AND Hour < toDateTime({{until:String}}, 'UTC') \
                 AND ({where_}) GROUP BY value HAVING value != '' ORDER BY points DESC, value LIMIT {{top:UInt32}}",
                field.sql
            ))
        }
        _ => None,
    };
    let rollup_sql = rolled.then(|| {
        format!(
            "SELECT p.1 AS kind, p.2 AS key, uniq(v) AS distinct FROM (SELECT {pairs} AS ps, \
             arrayConcat(mapValues(Attributes), mapValues({resources}), [ServiceName]) AS vs \
             FROM {ROLLUP_VIEW} WHERE MetricName = {{metric:String}} AND MetricType = {{kind:String}} \
             AND Hour >= toDateTime({{first_hour:String}}, 'UTC') AND Hour < toDateTime({{until:String}}, 'UTC') \
             AND ({where_})) ARRAY JOIN ps AS p, vs AS v GROUP BY kind, key ORDER BY kind, key LIMIT {{keys:UInt32}}"
        )
    });
    let keys_sql = (!point_time.is_empty()).then(|| {
        format!(
            "SELECT groupUniqArrayArray({{keys:UInt32}})(ps) AS pairs FROM (SELECT {pairs} AS ps FROM {table} \
             WHERE MetricName = {{metric:String}} AND {point_time} AND ({where_}) LIMIT {{sample:UInt32}})"
        )
    });
    let one_thread = || vec![("max_threads", SettingValue::Int(1))];
    let read = |sql: Option<String>, part: String, add: Vec<(&'static str, SettingValue)>| {
        let params = &params;
        async move {
            match sql {
                Some(sql) => Discovery::new(sql, params, "metrics", part)
                    .whole()
                    .settings(add)
                    .read(reader, scope)
                    .await
                    .map(Some),
                None => Ok(None),
            }
        }
    };
    let (rollup_rows, key_rows, value_rows) = tokio::try_join!(
        read(rollup_sql, "rollup.labels".into(), one_thread()),
        read(
            keys_sql,
            format!("{table}.label_keys"),
            vec![
                ("max_threads", SettingValue::Int(1)),
                ("max_block_size", SettingValue::Int(1_024)),
            ],
        ),
        read(values_sql, "rollup.values".into(), one_thread()),
    )?;
    let mut parts = Vec::new();
    for (rows, failure) in [&rollup_rows, &key_rows, &value_rows].into_iter().flatten() {
        let _ = rows;
        parts.extend(failure.clone());
    }
    failures.extend(parts);
    // A label authors never see is not listed, nor one the scope holds back, as results hold it back.
    let surface = |kind: &str, key: &str| -> Option<String> {
        match kind {
            "s" => Some("service.name".into()),
            "r" => (!scope.hides(key)).then(|| format!("resource.{key}")),
            _ => {
                (!is_hidden(key) && !scope.hides(key)).then(|| attribute_name(Signal::Metrics, key))
            }
        }
    };
    let mut labels: BTreeMap<String, Option<i64>> = BTreeMap::new();
    for row in rollup_rows.iter().flat_map(|(rows, _)| rows) {
        if let Some(name) = surface(&text(row, "kind"), &text(row, "key")) {
            labels.insert(name, Some(int(row, "distinct")));
        }
    }
    for row in key_rows.iter().flat_map(|(rows, _)| rows) {
        for pair in items(row, "pairs") {
            let (kind, key) = match pair {
                struct_ql::RowValue::Array(parts) if parts.len() == 2 => {
                    (text_of(&parts[0]), text_of(&parts[1]))
                }
                struct_ql::RowValue::Map(parts) if parts.len() == 2 => {
                    (text_of(&parts[0].1), text_of(&parts[1].1))
                }
                _ => continue,
            };
            if let Some(name) = surface(&kind, &key) {
                if matches!(
                    labels.get(&name),
                    None | Some(None) | Some(Some(0)) | Some(Some(1))
                ) {
                    labels.insert(name, None);
                }
            }
        }
    }
    let mut answer = LabelsAnswer {
        metric: Some(request.metric.clone()),
        labels: labels
            .into_iter()
            .map(|(name, distinct_values)| Label {
                name,
                distinct_values,
            })
            .collect(),
        ..LabelsAnswer::default()
    };
    if let (true, Some(until)) = (rolled, until) {
        answer.rolled_up = Some(json!({
            "start": format_datetime(&first_hour),
            "end": format_datetime(&until),
        }));
    }
    if request.values_of.is_some() {
        // None when no read listed them: no rolled-up hour, or the values part stopped at a limit.
        let stopped = failures.iter().any(|f| f.part == "rollup.values");
        answer.values = match value_rows {
            Some((rows, _)) if !stopped => {
                Some(rows.iter().map(|row| text(row, "value")).collect())
            }
            _ => None,
        };
    }
    answer.discovery_notice = notice(&failures);
    Ok(answer)
}
