//! What a monitor watches and which services (`monitor_kind_and_services`), worked out on read from
//! its stored rule. Nothing here is stored: an edit changes them at the next read. A rule that can't
//! be read as a condition has neither (null), unless a synthetic monitor owns it, and never fails a
//! read.

use serde_json::Value;
use struct_ql::contract::{CompoundKind, Detect, Leaf, Monitor};

use super::monitors_search::{condition_services, condition_source};
use crate::store::monitoring::MonitorRecord;
use crate::synthetic::alert::OWNER_LABEL;

/// A monitor's `kind` and `services`: `synthetic` for the rule a synthetic monitor owns
/// ([`OWNER_LABEL`]), `slo` for a burn-rate condition ([`is_slo_burn`]), else its first query's
/// signal; and the services its condition is scoped to ([`condition_services`]).
pub(crate) fn kind_and_services(
    monitor: &MonitorRecord,
) -> (Option<&'static str>, Option<Vec<String>>) {
    let owner = monitor.labels.get(OWNER_LABEL).and_then(Value::as_str);
    let synthetic = owner
        .is_some_and(|owner| !owner.is_empty())
        .then_some("synthetic");
    let Some(source) = condition_source(monitor) else {
        return (synthetic, None);
    };
    let document = &source.document;
    let services = condition_services(document);
    if synthetic.is_some() {
        return (synthetic, services);
    }
    if is_slo_burn(document) {
        return (Some("slo"), services);
    }
    let kind = document.queries.first().map(|query| query.signal.as_str());
    (kind, services)
}

/// `is_slo_burn`: an `all` of thresholds on burn-rate formulas, each a formula whose name or
/// expression says `burn`, with one shared limit.
pub(crate) fn is_slo_burn(document: &Monitor) -> bool {
    let Detect::Compound(compound) = &document.detect else {
        return false;
    };
    if compound.kind != CompoundKind::All {
        return false;
    }
    let mut thresholds = Vec::with_capacity(compound.conditions.len());
    for leaf in &compound.conditions {
        let Leaf::Threshold(threshold) = leaf else {
            return false;
        };
        thresholds.push(threshold);
    }
    // Formulas by name: a later formula of a name stands for it, as in a mapping built from them.
    let formula = |name: &str| document.formulas.iter().rev().find(|f| f.name == name);
    let on_burns = thresholds.iter().all(|threshold| {
        formula(&threshold.on).is_some_and(|f| {
            format!("{} {}", threshold.on, f.expression)
                .to_lowercase()
                .contains("burn")
        })
    });
    let Some((first, others)) = thresholds.split_first() else {
        return false;
    };
    on_burns
        && others
            .iter()
            .all(|threshold| threshold.op == first.op && threshold.value == first.value)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn monitor(source_type: &str, source_config: Value) -> MonitorRecord {
        MonitorRecord::for_tests("m", source_type, source_config)
    }

    fn condition(queries: Value, formulas: Value, detect: Value) -> MonitorRecord {
        monitor(
            "condition",
            json!({"condition": {
                "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
                "queries": queries, "formulas": formulas, "detect": detect,
            }}),
        )
    }

    fn count(name: &str, signal: &str, filter: Option<&str>) -> Value {
        let mut query = json!({"name": name, "signal": signal, "aggregation": "count()"});
        if let Some(filter) = filter {
            query["filter"] = json!(filter);
        }
        query
    }

    fn threshold(on: &str, op: &str, value: f64) -> Value {
        json!({"kind": "threshold", "on": on, "op": op, "value": value})
    }

    #[test]
    fn the_kind_is_the_first_query_s_signal_and_the_services_those_every_query_requires() {
        let one = condition(
            json!([count("a", "logs", Some("service.name = 'checkout'"))]),
            json!([]),
            threshold("a", ">", 1.0),
        );
        assert_eq!(
            kind_and_services(&one),
            (Some("logs"), Some(vec!["checkout".to_owned()]))
        );
        let both = condition(
            json!([
                count("a", "traces", Some("service.name IN ('pay', 'cart')")),
                count(
                    "b",
                    "logs",
                    Some("service.name = 'checkout' AND level = 'error'")
                ),
            ]),
            json!([]),
            threshold("a", ">", 1.0),
        );
        assert_eq!(
            kind_and_services(&both),
            (
                Some("traces"),
                Some(vec!["cart".into(), "checkout".into(), "pay".into()])
            )
        );
        let depth = json!({"name": "a", "signal": "metrics",
            "metric": {"metric": "queue.depth", "time": "latest", "space": "max"}});
        let unscoped = condition(json!([depth]), json!([]), threshold("a", ">", 1.0));
        assert_eq!(
            kind_and_services(&unscoped),
            (Some("metrics"), Some(vec![]))
        );
        // One query names a service and another reads every service: not known.
        let mixed = condition(
            json!([
                count("a", "logs", Some("service.name = 'checkout'")),
                count("b", "logs", None),
            ]),
            json!([]),
            threshold("a", ">", 1.0),
        );
        assert_eq!(kind_and_services(&mixed), (Some("logs"), None));
        // A rule that can't be read as a condition has neither.
        assert_eq!(
            kind_and_services(&monitor("condition", json!({"condition": "nope"}))),
            (None, None)
        );
    }

    /// A source decoding's text checks refuse can't be read as a condition either, as Python's
    /// `decode_condition_source` refuses it: a stored presentation link `urlsplit` refuses.
    #[test]
    fn a_stored_link_urlsplit_refuses_leaves_neither_kind_nor_services() {
        let linked = |url: &str| {
            let mut one = condition(
                json!([count("a", "logs", Some("service.name = 'checkout'"))]),
                json!([]),
                threshold("a", ">", 1.0),
            );
            one.source_config["condition"]["presentation"] = json!({
                "headline": "checkout logged {value} lines",
                "links": [{"label": "Runbook", "url": url}],
            });
            one
        };
        for refused in [
            "https://[a]@example.com/runbook",
            "https://\u{2100}@example.com/runbook",
        ] {
            assert_eq!(
                kind_and_services(&linked(refused)),
                (None, None),
                "{refused}"
            );
        }
        for taken in [
            "https://[a]@[::1]:8080/runbook",
            "https://[a]@v1.example.com/runbook",
        ] {
            assert_eq!(
                kind_and_services(&linked(taken)),
                (Some("logs"), Some(vec!["checkout".to_owned()])),
                "{taken}"
            );
        }
    }

    #[test]
    fn a_synthetic_monitor_s_rule_is_synthetic_whatever_its_condition_reads_as() {
        let owned = |mut monitor: MonitorRecord, owner: &str| {
            monitor.labels = json!({(OWNER_LABEL): owner, "team": "web"});
            kind_and_services(&monitor)
        };
        let logs = || {
            condition(
                json!([count("a", "logs", Some("service.name = 'checkout'"))]),
                json!([]),
                threshold("a", ">", 1.0),
            )
        };
        let services = Some(vec!["checkout".to_owned()]);
        assert_eq!(
            owned(logs(), "syn-1"),
            (Some("synthetic"), services.clone())
        );
        assert_eq!(owned(logs(), ""), (Some("logs"), services));
        let rule = crate::synthetic::alert::source_config("syn-1", "Checkout", 60);
        assert_eq!(
            owned(monitor("condition", rule), "syn-1"),
            (Some("synthetic"), Some(vec![]))
        );
        assert_eq!(
            owned(monitor("condition", json!({"condition": "nope"})), "syn-1"),
            (Some("synthetic"), None)
        );
    }

    #[test]
    fn a_burn_rate_condition_is_an_slo() {
        let burn = |op_b: &str, value_b: f64, detect_kind: &str| {
            condition(
                json!([
                    count("bad", "traces", Some("status = 'error'")),
                    count("total", "traces", None),
                ]),
                json!([
                    {"name": "fast_burn", "expression": "bad / total / 0.001", "unit": "1"},
                    {"name": "slow_burn", "expression": "bad / total / 0.001", "unit": "1"},
                ]),
                json!({"kind": detect_kind, "conditions": [
                    threshold("fast_burn", ">", 14.4),
                    threshold("slow_burn", op_b, value_b),
                ]}),
            )
        };
        assert_eq!(kind_and_services(&burn(">", 14.4, "all")).0, Some("slo"));
        // Two limits, `any`, or a leaf that is not a threshold on a burn formula: not one.
        assert_eq!(kind_and_services(&burn(">", 6.0, "all")).0, Some("traces"));
        assert_eq!(kind_and_services(&burn(">", 14.4, "any")).0, Some("traces"));
    }
}
