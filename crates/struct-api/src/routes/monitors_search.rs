//! The services a monitor names in its condition's filters: for the list's search, where a monitor
//! whose every query requires `service.name = 'checkout'` is found by searching for `checkout`, and
//! for the services a monitor's answer says it is scoped to ([`condition_services`]).

use std::collections::BTreeSet;

use serde_json::Value;
use struct_monitors::monitor_conditions::{text_checks, TextChecks};
use struct_ql::contract::Monitor;
use struct_ql::monitor_conditions::ConditionSource;
use struct_ql::monitor_presets::{monitor_condition_source, MonitorRow};
use struct_ql::parse::{parse_filter, FilterNode, Value as Literal};
use struct_ql::Json;

use crate::store::monitoring::MonitorRecord;
use crate::store::telemetry::check;

/// The positive literal services a filter names, and whether every branch names one.
pub(crate) fn filter_services(node: &FilterNode) -> (BTreeSet<String>, bool) {
    match node {
        FilterNode::And(items) | FilterNode::Or(items) => {
            let branches: Vec<(BTreeSet<String>, bool)> =
                items.iter().map(filter_services).collect();
            let names = branches
                .iter()
                .flat_map(|(names, _)| names.iter().cloned())
                .collect();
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
        } if key == "service.name" && op == "=" && !name.is_empty() => {
            (BTreeSet::from([name.clone()]), true)
        }
        FilterNode::In {
            key,
            values,
            negated: false,
        } if key == "service.name" => {
            let names: BTreeSet<String> = values
                .iter()
                .filter_map(|value| match value {
                    Literal::Str(name) if !name.is_empty() => Some(name.clone()),
                    _ => None,
                })
                .collect();
            let all_named = values
                .iter()
                .all(|value| matches!(value, Literal::Str(name) if names.contains(name)));
            let restricted = !names.is_empty() && all_named;
            (names, restricted)
        }
        _ => (BTreeSet::new(), false),
    }
}

fn json_of(value: &Value) -> Option<Json> {
    Json::parse(&serde_json::to_string(value).ok()?).ok()
}

/// The condition a monitor's check runs (`monitor_condition_source`): its own, or its template's
/// preset. None for a monitor whose source does not decode, its text checks included: Python's
/// `decode_condition_source` runs them as it decodes, so a source they refuse (a presentation link
/// `urlsplit` refuses, say) has no condition there either. A check this build can't make decides
/// nothing here.
pub(crate) fn condition_source(monitor: &MonitorRecord) -> Option<ConditionSource> {
    let source_config = json_of(&monitor.source_config)?;
    let threshold = json_of(&monitor.threshold)?;
    let row = MonitorRow {
        source_type: &monitor.source_type,
        source_config: &source_config,
        threshold: &threshold,
        evaluation_window_seconds: Some(monitor.evaluation_window_seconds),
        cadence_seconds: Some(monitor.cadence_seconds),
        group_by_keys: &monitor.group_by_keys,
    };
    let source = monitor_condition_source(row).ok()?;
    match text_checks(&source.document, &*check::parser()) {
        TextChecks::DoesNotCompile(_) => None,
        TextChecks::Pass | TextChecks::Unsupported(_) => Some(source),
    }
}

/// `condition_services`: the services a condition is scoped to, the `service.name` values every
/// query requires, sorted. None named when no query names a service (it reads every service); not
/// known (`None`) when a filter does not parse, or some queries name a service while others read
/// every one.
pub(crate) fn condition_services(document: &Monitor) -> Option<Vec<String>> {
    let mut names = BTreeSet::new();
    let mut every_scoped = true;
    for query in &document.queries {
        let (named, scoped) = match query.filter_text() {
            Some(filter) => filter_services(&parse_filter(filter).ok()?),
            None => (BTreeSet::new(), false),
        };
        names.extend(named);
        every_scoped &= scoped;
    }
    if names.is_empty() {
        return Some(Vec::new());
    }
    every_scoped.then(|| names.into_iter().collect())
}

/// Every service a monitor's condition (or its template's preset) names in a filter. Nothing for a
/// monitor whose source does not decode.
pub(crate) fn search_services(monitor: &MonitorRecord) -> BTreeSet<String> {
    let Some(source) = condition_source(monitor) else {
        return BTreeSet::new();
    };
    let mut names = BTreeSet::new();
    for query in &source.document.queries {
        let Some(filter) = query.filter_text() else {
            continue;
        };
        match parse_filter(filter) {
            Ok(node) => names.extend(filter_services(&node).0),
            Err(_) => return BTreeSet::new(),
        }
    }
    names
}
