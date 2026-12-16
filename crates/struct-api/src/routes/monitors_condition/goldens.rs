use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use struct_monitors::named_sets::NamedSetTimeline;

use super::{
    admit_condition, anomaly_band_state, canonical_source_config, card_summary,
    check_condition_fields, expand_preset, presented, refuse_each_new_row_hold, template_condition,
    threshold_problem, unoffered_preset, validate_group_by_keys, validate_monitor_labels,
    AdmittedCondition, BandSummary,
};
use crate::routes::resolve_no_data_behavior;
use crate::MonitorCatalog;

/// The cases a file of them holds, each with its line.
pub fn condition_cases(path: &Path) -> Result<Vec<(usize, Value)>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str(line)
                .map(|case| (index + 1, case))
                .map_err(|error| format!("{} line {}: {error}", path.display(), index + 1))
        })
        .collect()
}

fn texts(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn admitted_json(admitted: &AdmittedCondition) -> Value {
    json!({
        "window": admitted.evaluation_window_seconds,
        "cadence": admitted.cadence_seconds,
        "group_by_keys": admitted.group_by_keys,
        "threshold": admitted.threshold,
    })
}

fn time(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or_default()
}

/// What this crate answers for one case, in the case's `out` shape, as a server offering `catalog` and
/// holding `named_sets` answers it.
pub fn condition_answer(
    case: &Value,
    catalog: &MonitorCatalog,
    named_sets: &[Arc<NamedSetTimeline>],
) -> Value {
    match case["kind"].as_str().unwrap_or("") {
        "admit" => {
            let source = &case["source_config"];
            match admit_condition(source) {
                Err(errors) => json!({"errors": presented(catalog, named_sets, errors)}),
                Ok(admitted) => {
                    let mut out = admitted_json(&admitted);
                    let threshold = admitted.threshold.clone().unwrap_or_else(|| json!({}));
                    out["card"] = json!(card_summary(
                        catalog,
                        "condition",
                        &admitted.source_config,
                        &threshold,
                        admitted.evaluation_window_seconds,
                        &admitted.group_by_keys
                    ));
                    let given = json!({
                        "condition": source.get("condition").cloned().unwrap_or(Value::Null),
                        "preset": source.get("preset").cloned().unwrap_or(Value::Null),
                    });
                    out["stored"] = if admitted.source_config == given {
                        json!("as_given")
                    } else {
                        admitted.source_config
                    };
                    json!({"ok": out})
                }
            }
        }
        "fields" => {
            let fixed = &case["admitted"];
            let admitted = AdmittedCondition {
                source_config: Value::Null,
                evaluation_window_seconds: fixed["window"].as_i64().unwrap_or(0),
                cadence_seconds: fixed["cadence"].as_i64().unwrap_or(0),
                group_by_keys: texts(&fixed["group_by_keys"]),
                threshold: Some(fixed["threshold"].clone()).filter(|t| !t.is_null()),
            };
            let sent = &case["sent"];
            let keys = texts(&sent["keys"]);
            match check_condition_fields(
                &admitted,
                sent.get("window").and_then(Value::as_i64),
                sent.get("cadence").and_then(Value::as_i64),
                &keys,
                sent.get("threshold"),
                sent.get("stored"),
            ) {
                Ok(()) => json!({"ok": null}),
                Err(errors) => {
                    json!({"status": 400, "code": "invalid_condition", "errors": errors})
                }
            }
        }
        "threshold_problem" => json!(threshold_problem(
            Some(&case["sent"]).filter(|v| !v.is_null()),
            Some(&case["derived"]).filter(|v| !v.is_null()),
            Some(&case["stored"]).filter(|v| !v.is_null()),
        )),
        "each_new_row_hold" => {
            let for_seconds = case["for_seconds"].as_i64().unwrap_or(0);
            match refuse_each_new_row_hold(&case["source_config"], for_seconds) {
                Ok(()) => json!({"ok": null}),
                Err(errors) => {
                    json!({"status": 400, "code": "invalid_condition", "errors": errors})
                }
            }
        }
        "template" => {
            let form = &case["form"];
            let keys = texts(&form["keys"]);
            match template_condition(
                &form["source_config"],
                &form["threshold"],
                form["window"].as_i64().unwrap_or(0),
                form["cadence"].as_i64(),
                &keys,
            ) {
                Err(text) => json!({"error": text}),
                Ok(admitted) => {
                    let mut out = admitted_json(&admitted);
                    out["stored"] = admitted.source_config;
                    json!({"ok": out})
                }
            }
        }
        "card" => {
            let keys = texts(&case["keys"]);
            json!({"card": card_summary(
                catalog,
                case["source_type"].as_str().unwrap_or(""),
                &case["source_config"],
                &case["threshold"],
                case["window"].as_i64().unwrap_or(0),
                &keys,
            )})
        }
        "expand" => {
            let request = &case["request"];
            let keys = texts(&request["groupByKeys"]);
            let preset_id = request["presetId"].as_str().unwrap_or("");
            let expanded = match unoffered_preset(catalog, preset_id) {
                Some(errors) => Err(errors),
                None => expand_preset(
                    preset_id,
                    &request["params"],
                    request["threshold"]["comparator"].as_str().unwrap_or(""),
                    request["threshold"]["value"].as_f64().unwrap_or(0.0),
                    request["evaluationWindowSeconds"].as_i64().unwrap_or(0),
                    request["cadenceSeconds"].as_i64().unwrap_or(0),
                    &keys,
                ),
            };
            match expanded {
                Ok(source) => json!({"ok": source}),
                Err(errors) => json!({"status": 400, "code": "invalid_preset", "errors": errors}),
            }
        }
        "group_keys" => match validate_group_by_keys(&case["value"]) {
            Ok(keys) => json!({"ok": keys}),
            Err(text) => json!({"error": text}),
        },
        "labels" => match validate_monitor_labels(&case["value"]) {
            Ok(()) => json!({"ok": null}),
            Err(text) => json!({"error": text}),
        },
        "canonical" => canonical_source_config(&case["value"]),
        "no_data" => json!(resolve_no_data_behavior(
            catalog,
            case["source_type"].as_str().unwrap_or(""),
            &case["source_config"],
            case["requested"].as_str(),
        )),
        "band_state" => {
            let summary = case["summary"].as_object().map(|summary| BandSummary {
                oldest_trained_at: summary["oldest"]
                    .as_object()
                    .map(|o| {
                        o.iter()
                            .map(|(k, v)| (k.clone(), time(v.as_str().unwrap_or(""))))
                            .collect()
                    })
                    .unwrap_or_default(),
                groups: summary["groups"]
                    .as_object()
                    .map(|o| {
                        o.iter()
                            .map(|(k, v)| (k.clone(), v.as_i64().unwrap_or(0)))
                            .collect()
                    })
                    .unwrap_or_default(),
            });
            json!(anomaly_band_state(
                case["source_type"].as_str().unwrap_or(""),
                &case["source_config"],
                summary.as_ref(),
                time(case["now"].as_str().unwrap_or("")),
            ))
        }
        other => json!({"unknown_kind": other}),
    }
}

pub fn condition_matches(case: &Value, answer: &Value) -> bool {
    let expected = &case["out"];
    expected == answer
}
