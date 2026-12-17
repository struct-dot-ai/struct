//! What an SLO counts, and the conditions of its two burn alerts.
//!
//! An SLO counts the server spans of one service (`service.name = … AND kind = 'server'`), narrowed
//! by its filter. A span is bad when it failed (`status = 'error'`, an availability SLO) or took
//! longer than the threshold (`duration > N`, a latency SLO). The budget is the share the target
//! leaves: `1 - target / 100` of what was counted.
//!
//! Each burn alert is an ordinary condition monitor in the shape of the condition guide's
//! `slo_burn` example, so an alert card reads it as an SLO burn: four counts, two burn formulas that
//! divide the bad share by the budget, and `all` of two thresholds at one rate. It fires when both
//! its short and its long window burn faster than the rate:
//!
//! - fast: 14.4 over 1 hour and over 5 minutes (2% of a 30-day budget in an hour);
//! - slow: 6 over 6 hours and over 30 minutes (5% of a 30-day budget in six hours).
//!
//! Rollups serve every count of an availability SLO, so both alerts check every 5 minutes. A latency
//! SLO's bad count filters on `duration`, which no rollup can answer, so it reads raw spans: its fast
//! alert still checks every 5 minutes, and its slow alert every hour.

use serde_json::{json, Value};
use struct_ql::contract::Signal;
use struct_ql::parse::{parse_filter, FilterNode, Unparsed};
use struct_ql::presentation::{escape_literal, HEADLINE_MAX, SUBJECT_MAX};
use struct_ql::pyfmt::{format_g, py_round, strip};
use struct_ql::rollups::{rollup_fields, rollups};

/// One of an SLO's two burn alerts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BurnAlert {
    /// `fast` or `slow`: the value of the alert's label.
    pub kind: &'static str,
    pub label: &'static str,
    pub rate: f64,
    pub long: &'static str,
    pub long_seconds: i64,
    pub short: &'static str,
    pub short_seconds: i64,
}

impl BurnAlert {
    /// The share of the window's budget this rate uses in its long window, in percent.
    pub fn budget_percent(&self, window_days: i64) -> f64 {
        let share = self.rate * self.long_seconds as f64 / (window_days * 86400) as f64 * 100.0;
        py_round(share, 3).unwrap_or(share)
    }

    /// How often its monitor checks: every hour for a latency SLO's slow alert, else every 5
    /// minutes.
    pub fn cadence(&self, indicator: Indicator) -> &'static str {
        if indicator == Indicator::Latency && self.kind == "slow" {
            "1h"
        } else {
            "5m"
        }
    }

    pub fn cadence_seconds(&self, indicator: Indicator) -> i64 {
        match self.cadence(indicator) {
            "1h" => 3600,
            _ => 300,
        }
    }
}

pub(crate) const FAST: BurnAlert = BurnAlert {
    kind: "fast",
    label: "fast burn",
    rate: 14.4,
    long: "1h",
    long_seconds: 3600,
    short: "5m",
    short_seconds: 300,
};

pub(crate) const SLOW: BurnAlert = BurnAlert {
    kind: "slow",
    label: "slow burn",
    rate: 6.0,
    long: "6h",
    long_seconds: 21600,
    short: "30m",
    short_seconds: 1800,
};

/// The fast alert, then the slow one.
pub(crate) const ALERTS: [BurnAlert; 2] = [FAST, SLOW];

/// The longest window a latency SLO may have: how long a request took is read from raw spans.
pub(crate) const LATENCY_MAX_WINDOW_DAYS: i64 = 30;

/// Fields the SLO sets itself, so a filter may not name them.
const SET_BY_SLO: [&str; 8] = [
    "service.name",
    "resource.service.name",
    "kind",
    "span.kind",
    "status",
    "status_code",
    "otel.status_code",
    "duration",
];

const FILTER_FIELDS_HINT: &str = "http.route, http.request.method, http.response.status_code, \
     span.name, resource.deployment.environment or gen_ai.*";

/// Which requests are good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Indicator {
    /// A request is good when it did not fail.
    Availability,
    /// A request is good when it took at most the threshold.
    Latency,
}

impl Indicator {
    pub fn parse(text: &str) -> Option<Indicator> {
        match text {
            "availability" => Some(Indicator::Availability),
            "latency" => Some(Indicator::Latency),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Indicator::Availability => "availability",
            Indicator::Latency => "latency",
        }
    }
}

/// Why a definition can't be stored or read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refused {
    /// `400 invalid_slo`, with what to change.
    Invalid(String),
    /// The filter parser stopped without an answer, where the hosted API would have one.
    Unparsed(String),
}

/// What an SLO counts and aims for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Definition {
    pub service: String,
    pub filter: Option<String>,
    pub indicator: Indicator,
    pub latency_threshold_ms: Option<i64>,
    /// The target in thousandths of a percent: 99900 is 99.9%.
    pub target_thousandths: i64,
}

impl Definition {
    /// The share of requests that may fail: `1 - target / 100`.
    pub fn allowed_share(&self) -> f64 {
        (100_000 - self.target_thousandths) as f64 / 100_000.0
    }

    /// The budget as the burn formulas divide by it: `0.001` for 99.9.
    pub fn divisor(&self) -> String {
        let digits = format!("0.{:05}", 100_000 - self.target_thousandths);
        digits.trim_end_matches('0').to_owned()
    }

    /// What it counts.
    pub fn counted(&self) -> String {
        let base = format!(
            "service.name = {} AND kind = 'server'",
            quote(&self.service)
        );
        match &self.filter {
            Some(filter) if !filter.is_empty() => format!("{base} AND ({filter})"),
            _ => base,
        }
    }

    /// What of that is bad.
    pub fn bad(&self) -> String {
        match self.indicator {
            Indicator::Latency => format!(
                "{} AND duration > {}",
                self.counted(),
                self.latency_threshold_ms.unwrap_or(0)
            ),
            Indicator::Availability => format!("{} AND status = 'error'", self.counted()),
        }
    }
}

/// A text as a quoted filter value.
pub(crate) fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn leaves<'n>(node: &'n FilterNode, out: &mut Vec<&'n FilterNode>) {
    match node {
        FilterNode::Or(items) | FilterNode::And(items) => {
            for item in items {
                leaves(item, out);
            }
        }
        FilterNode::Not(item) => leaves(item, out),
        leaf => out.push(leaf),
    }
}

/// The filter as stored (`None` for none): it must parse, compare fields with values, and use only
/// fields the span rollups keep, so the SLO reads rollups over its window.
pub(crate) fn checked_filter(text: Option<&str>) -> Result<Option<String>, Refused> {
    let text = strip(text.unwrap_or(""));
    if text.is_empty() {
        return Ok(None);
    }
    let node = match parse_filter(text) {
        Ok(node) => node,
        Err(Unparsed::Syntax(error)) => {
            return Err(Refused::Invalid(format!(
                "Could not read this filter ({}). Write it like http.route = '/v1/login'.",
                error.to_condition_error().message
            )))
        }
        Err(Unparsed::Failed(reason)) => return Err(Refused::Unparsed(reason)),
    };
    let mut found = Vec::new();
    leaves(&node, &mut found);
    let mut keys: Vec<&str> = Vec::new();
    for leaf in found {
        let key =
            match leaf {
                FilterNode::Cmp { key, .. }
                | FilterNode::Between { key, .. }
                | FilterNode::In { key, .. } => key,
                _ => return Err(Refused::Invalid(
                    "A filter compares fields with values, such as http.route = '/v1/login': no \
                     EXISTS, text search, functions or IN query()."
                        .into(),
                )),
            };
        if SET_BY_SLO.contains(&key.to_lowercase().as_str()) {
            return Err(Refused::Invalid(format!(
                "{key} is set by the SLO itself: it counts server spans of its service, and its \
                 indicator says which are bad. Filter on other fields."
            )));
        }
        keys.push(key);
    }
    let kept = rollup_fields(Signal::Traces, keys.iter().copied(), &rollups());
    if let Some(missing) = keys.iter().find(|key| !kept.contains(**key)) {
        return Err(Refused::Invalid(format!(
            "{missing} is not kept by the span rollups, so the SLO could not be read over its \
             window. Filter on {FILTER_FIELDS_HINT}."
        )));
    }
    Ok(Some(text.to_owned()))
}

/// The definition as stored, or why it can't be.
pub(crate) fn checked_definition(
    service: &str,
    filter: Option<&str>,
    indicator: Indicator,
    latency_threshold_ms: Option<i64>,
    target_thousandths: i64,
    window_days: i64,
) -> Result<Definition, Refused> {
    let service = strip(service);
    if service.is_empty() {
        return Err(Refused::Invalid(
            "Name the service whose requests the SLO counts.".into(),
        ));
    }
    let latency_threshold_ms = match indicator {
        Indicator::Latency => {
            if latency_threshold_ms.is_none() {
                return Err(Refused::Invalid(
                    "A latency SLO needs latencyThresholdMs: how fast is fast enough.".into(),
                ));
            }
            if window_days > LATENCY_MAX_WINDOW_DAYS {
                return Err(Refused::Invalid(format!(
                    "A latency SLO's window is at most {LATENCY_MAX_WINDOW_DAYS} days: how long each \
                     request took is read from raw spans, which are kept 30 days."
                )));
            }
            latency_threshold_ms
        }
        Indicator::Availability => None,
    };
    Ok(Definition {
        service: service.to_owned(),
        filter: checked_filter(filter)?,
        indicator,
        latency_threshold_ms,
        target_thousandths,
    })
}

/// The condition document of one burn alert.
pub(crate) fn burn_condition(definition: &Definition, alert: &BurnAlert) -> Value {
    let (short, long) = (alert.short, alert.long);
    let divisor = definition.divisor();
    let (counted, bad) = (definition.counted(), definition.bad());
    let rest = format!(
        " is burning its error budget at {{burn_{short}}}× ({short}) and {{burn_{long}}}× ({long})"
    );
    let room = HEADLINE_MAX.saturating_sub(rest.chars().count());
    let count = |name: String, filter: &str, window: &str| json!({"name": name, "signal": "traces", "filter": filter, "aggregation": "count()", "window": window});
    json!({
        "version": "struct-condition/1",
        "kind": "monitor",
        "queries": [
            count(format!("bad_{short}"), &bad, short),
            count(format!("all_{short}"), &counted, short),
            count(format!("bad_{long}"), &bad, long),
            count(format!("all_{long}"), &counted, long),
        ],
        "formulas": [
            {"name": format!("burn_{short}"), "expression": format!("(bad_{short} / all_{short}) / {divisor}"), "unit": "1"},
            {"name": format!("burn_{long}"), "expression": format!("(bad_{long} / all_{long}) / {divisor}"), "unit": "1"},
        ],
        "cadence": alert.cadence(definition.indicator),
        "detect": {"kind": "all", "conditions": [
            {"kind": "threshold", "on": format!("burn_{short}"), "op": ">", "value": alert.rate},
            {"kind": "threshold", "on": format!("burn_{long}"), "op": ">", "value": alert.rate},
        ]},
        "presentation": {
            "headline": escape_literal(&definition.service, room) + &rest,
            "subject": definition.service.chars().take(SUBJECT_MAX).collect::<String>(),
        },
    })
}

/// The name of an SLO's alert monitor.
pub(crate) fn monitor_name(slo_name: &str, alert: &BurnAlert) -> String {
    format!("SLO {slo_name}: {}", alert.label)
}

/// The description of an SLO's alert monitor.
pub(crate) fn monitor_description(slo_name: &str, alert: &BurnAlert, window_days: i64) -> String {
    format!(
        "The {} alert of the SLO {slo_name}: fires when {}% of its {window_days}-day error budget \
         goes in {} h ({}x). It changes, turns off and is deleted with its SLO.",
        alert.label,
        format_g(alert.budget_percent(window_days)),
        alert.long_seconds / 3600,
        format_g(alert.rate),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(filter: Option<&str>) -> Definition {
        checked_definition(
            "checkout",
            filter,
            Indicator::Availability,
            None,
            99_900,
            30,
        )
        .unwrap()
    }

    fn refusal(
        filter: Option<&str>,
        indicator: Indicator,
        threshold: Option<i64>,
        window_days: i64,
    ) -> String {
        match checked_definition(
            "checkout",
            filter,
            indicator,
            threshold,
            99_900,
            window_days,
        ) {
            Err(Refused::Invalid(text)) => text,
            other => panic!("refused as invalid, not {other:?}"),
        }
    }

    #[test]
    fn an_slo_counts_server_spans_of_its_service_and_its_alerts_are_slo_burns() {
        let slo = definition(Some("http.route = '/v1/pay'"));
        assert_eq!(
            slo.counted(),
            "service.name = 'checkout' AND kind = 'server' AND (http.route = '/v1/pay')"
        );
        assert_eq!(slo.bad(), format!("{} AND status = 'error'", slo.counted()));
        let fast = burn_condition(&slo, &FAST);
        let slow = burn_condition(&slo, &SLOW);
        let expressions = |doc: &Value| -> Vec<String> {
            doc["formulas"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["expression"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            expressions(&fast),
            ["(bad_5m / all_5m) / 0.001", "(bad_1h / all_1h) / 0.001"]
        );
        assert_eq!(
            expressions(&slow),
            ["(bad_30m / all_30m) / 0.001", "(bad_6h / all_6h) / 0.001"]
        );
        assert_eq!(
            (fast["cadence"].as_str(), slow["cadence"].as_str()),
            (Some("5m"), Some("5m"))
        );
        assert_eq!(fast["detect"]["conditions"][1]["value"], json!(14.4));
        assert_eq!(slow["detect"]["conditions"][0]["value"], json!(6.0));
        assert_eq!(
            fast["presentation"]["headline"],
            json!("checkout is burning its error budget at {burn_5m}× (5m) and {burn_1h}× (1h)")
        );
        let latency =
            checked_definition("checkout", None, Indicator::Latency, Some(300), 99_000, 30)
                .unwrap();
        assert_eq!(
            latency.bad(),
            "service.name = 'checkout' AND kind = 'server' AND duration > 300"
        );
        assert_eq!(burn_condition(&latency, &SLOW)["cadence"], json!("1h"));
        assert_eq!(burn_condition(&latency, &FAST)["cadence"], json!("5m"));
    }

    #[test]
    fn a_definition_the_rollups_cannot_read_is_refused_with_what_to_change() {
        type Case = (
            Option<&'static str>,
            Indicator,
            Option<i64>,
            i64,
            &'static str,
        );
        let cases: [Case; 7] = [
            (
                Some("duration > 300"),
                Indicator::Availability,
                None,
                30,
                "set by the SLO itself",
            ),
            (
                Some("status = 'error'"),
                Indicator::Availability,
                None,
                30,
                "set by the SLO itself",
            ),
            (
                Some("user.id = 'u-1'"),
                Indicator::Availability,
                None,
                30,
                "not kept by the span rollups",
            ),
            (
                Some("http.route EXISTS"),
                Indicator::Availability,
                None,
                30,
                "compares fields with values",
            ),
            (
                Some("http.route ="),
                Indicator::Availability,
                None,
                30,
                "Could not read this filter",
            ),
            (
                None,
                Indicator::Latency,
                None,
                30,
                "needs latencyThresholdMs",
            ),
            (None, Indicator::Latency, Some(300), 90, "at most 30 days"),
        ];
        for (filter, indicator, threshold, days, why) in cases {
            let text = refusal(filter, indicator, threshold, days);
            assert!(text.contains(why), "{filter:?}: {text}");
        }
    }

    #[test]
    fn the_divisor_and_the_allowed_share_are_the_target_s_exact_decimal() {
        let share = |target| Definition {
            target_thousandths: target,
            ..definition(None)
        };
        assert_eq!(share(99_900).divisor(), "0.001");
        assert_eq!(share(99_000).divisor(), "0.01");
        assert_eq!(share(90_000).divisor(), "0.1");
        assert_eq!(share(99_999).divisor(), "0.00001");
        assert_eq!(share(1).divisor(), "0.99999");
        assert_eq!(share(99_900).allowed_share(), 0.001);
        assert_eq!(share(99_950).allowed_share(), 0.0005);
        assert_eq!(share(97_500).allowed_share(), 0.025);
    }

    #[test]
    fn a_service_name_is_quoted_and_escaped() {
        let slo = checked_definition("  o'k\\x  ", None, Indicator::Availability, None, 99_000, 7)
            .unwrap();
        assert_eq!(slo.service, "o'k\\x");
        assert_eq!(
            slo.counted(),
            "service.name = 'o\\'k\\\\x' AND kind = 'server'"
        );
        assert_eq!(
            checked_definition(" ", None, Indicator::Availability, None, 99_000, 7),
            Err(Refused::Invalid(
                "Name the service whose requests the SLO counts.".into()
            ))
        );
    }

    #[test]
    fn an_alert_monitor_is_named_and_described_for_its_slo() {
        assert_eq!(monitor_name("Checkout", &FAST), "SLO Checkout: fast burn");
        assert_eq!(
            monitor_description("Checkout", &FAST, 30),
            "The fast burn alert of the SLO Checkout: fires when 2% of its 30-day error budget goes \
             in 1 h (14.4x). It changes, turns off and is deleted with its SLO."
        );
        assert_eq!(
            monitor_description("Checkout", &SLOW, 7),
            "The slow burn alert of the SLO Checkout: fires when 21.429% of its 7-day error budget \
             goes in 6 h (6x). It changes, turns off and is deleted with its SLO."
        );
        assert_eq!(FAST.budget_percent(90), 0.667);
        assert_eq!(SLOW.budget_percent(90), 1.667);
        assert_eq!(FAST.budget_percent(7), 8.571);
    }
}
