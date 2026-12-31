//! The unit of a monitor's value, as the alert words ask for it.
//!
//! A card labels each number with its unit: a formula's declared one, a query's from its
//! aggregation or its metric's instrument. The units themselves are the condition language's, in
//! Struct QL ([`struct_ql::units`]: the list, `dimension`, `convert` and `standard_unit`); this
//! module asks it the one question the words ask, with no parser to pass and nothing to refuse.

use std::collections::BTreeMap;

use struct_ql::contract::Monitor;
use struct_ql::TextParser;

use crate::seams::MetricDisplay;

/// `_metric_units`: the unit the catalog gives each metric the queries read, when it gives one.
pub(crate) fn metric_units(doc: &Monitor, display: &MetricDisplay) -> BTreeMap<String, String> {
    let metrics = doc.queries.iter().filter_map(|query| query.metric.as_ref());
    metrics
        .filter_map(|metric| {
            let unit = display.label(&metric.metric)?.unit.as_deref();
            let unit = unit.filter(|unit| !unit.is_empty())?;
            Some((metric.metric.clone(), unit.to_string()))
        })
        .collect()
}

/// `units.output_unit(doc, name, metric_units)`: the unit of the value named `name` (a query, trace
/// operator or formula of `doc`), or `None` when it isn't known. `metric_units` maps a metric's
/// name to its instrument unit, as the metric labels give it; an empty unit is no unit.
///
/// A formula has its declared unit and a trace operator counts traces (`{count}`). A traces or logs
/// query's unit follows its aggregation: `count()` and `count_distinct()` are `{count}`, `rate()`
/// `{count}/s`, and the others keep their field's unit (`duration` is `ms`, `timestamp` `s`, an
/// attribute none). A metric's follows its time reducer: `count` is `{count}`, `rate` the
/// instrument unit per second (`By/s`), the others the instrument unit. `"value"` is a name like
/// any other here: the words give the compared value's unit themselves.
pub fn output_unit(
    doc: &Monitor,
    name: &str,
    metric_units: &BTreeMap<String, String>,
) -> Option<String> {
    let metric_units: Vec<(String, String)> = metric_units
        .iter()
        .map(|(metric, unit)| (metric.clone(), unit.clone()))
        .collect();
    // Struct QL refuses only for a parser that lacks a tree; this one parses every aggregation
    // itself (an aggregation that doesn't parse has no unit), so the answer is always Python's.
    struct_ql::units::output_unit(doc, name, &metric_units, &TextParser::new())
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use struct_ql::json::Json;

    use super::*;
    use crate::breadth::{breadth_view, BreadthFiring};
    use crate::legs::{legs_of, LegsInput};
    use crate::render::CardView;
    use crate::seams::MetricLabel;
    use crate::shared::{condition_of, MonitorSource};
    use crate::wording::Wording;

    /// The metric `net.bytes` per service, read as `time` says and checked by `detect`.
    fn monitor(time: &str, detect: &str) -> MonitorSource {
        let source = format!(
            r#"{{"condition": {{"kind": "monitor", "window": "5m", "cadence": "1m", "queries": [
                {{"name": "A", "signal": "metrics", "groupBy": ["service.name"],
                  "metric": {{"metric": "net.bytes", "time": "{time}", "space": "sum"}}}}],
                "detect": {detect}}}, "preset": null}}"#
        );
        MonitorSource {
            source_type: "condition".into(),
            source_config: Json::parse(&source).unwrap(),
        }
    }

    /// A catalog that says `net.bytes` was sent in bytes.
    fn catalog() -> MetricDisplay {
        let label = MetricLabel::from_catalog(None, Some("By"), None).unwrap();
        MetricDisplay {
            labels: BTreeMap::from([("net.bytes".to_string(), label)]),
        }
    }

    #[test]
    fn a_share_of_groups_card_shows_its_groups_values_in_their_unit_and_the_share_in_percent() {
        for (time, limit, worst) in [
            ("latest", "1 GB", "2 GB"),
            ("rate", "1 GB/s", "2 GB/s"),
            ("count", "1,073,741,824", "2,147,483,648"),
        ] {
            let source = monitor(
                time,
                r#"{"kind": "threshold", "on": "A", "op": ">", "value": 1073741824, "minShareOfGroups": 0.25}"#,
            );
            let details = r#"{"facts": {"current": 0.4, "breadth": {"breaching": 2, "considered": 5,
                "worst": [{"group": "service.name=checkout", "value": 2147483648}]}}}"#;
            let at = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
            let firing = BreadthFiring {
                source: &source,
                name: "traffic",
                severity: "critical",
                evaluation_window_seconds: 300,
                evaluation_details: &Json::parse(details).unwrap(),
                query_value: Some(0.4),
                started_at: at,
                ended_at: None,
            };
            let words = Wording::new(String::new(), None, None, None, None);
            let mut base = CardView::new("f", "", "critical", "traffic", vec![], words, false, at);
            base.metric_display = catalog();
            let view = breadth_view(&firing, &base, &BTreeMap::new(), &TextParser::new()).unwrap();
            let words = view.wording;
            let sentence = format!("40% of services are over {limit} (2 of 5)");
            assert_eq!(words.sentence, sentence);
            assert_eq!(words.limit_text.unwrap(), "fires at 25% of services");
            assert_eq!(words.parts_text.unwrap(), format!("worst checkout {worst}"));
            let detail = format!("limit {limit} per service");
            assert_eq!(words.detail_text.unwrap(), detail);
        }
    }

    #[test]
    fn each_condition_of_a_several_signals_card_is_worded_in_its_query_s_unit() {
        let source = monitor(
            "rate",
            r#"{"kind": "any", "conditions": [
                {"kind": "threshold", "on": "A", "op": ">", "value": 1048576},
                {"kind": "anomaly", "on": "A", "direction": "both"}]}"#,
        );
        let parser = TextParser::new();
        let doc = condition_of(&source, &parser).flatten().unwrap();
        let facts = r#"{"leaves": [{"fires": true, "value": 2097152},
            {"fires": true, "value": 2097152, "low": 524288, "high": 1048576}]}"#;
        let input = LegsInput {
            facts: Some(&Json::parse(facts).unwrap()),
            window_seconds: 300,
            group: &[],
            metric_display: &catalog(),
            heading: "",
            extra_nouns: &BTreeMap::new(),
        };
        let legs = legs_of(&doc, &input, &parser).unwrap();
        assert_eq!(legs[0].sentence, "net.bytes is at 2 MB/s");
        assert_eq!(legs[0].limit_text.as_deref(), Some("limit 1 MB/s"));
        let unusual = "net.bytes is 2 MB/s, outside usual 512 KB/s\u{2013}1 MB/s";
        assert_eq!(legs[1].sentence, unusual);
    }
}
