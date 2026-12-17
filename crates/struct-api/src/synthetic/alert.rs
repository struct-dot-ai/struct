//! The monitor a synthetic monitor owns: an ordinary condition monitor over its own count.
//!
//! The condition compares the latest `synthetic.monitor.consecutive_failures` of one synthetic
//! monitor with [`FAILED_RUNS`]. The runner keeps that count, so the rule never counts points
//! itself, and it ignores missing data: a run that did not happen is never a failed one. The
//! count's series is the same for the synthetic monitor's whole life
//! ([`super::otlp::Identity::count_resource`]).
//!
//! Every rule carries its synthetic monitor's id under [`OWNER_LABEL`], so a create that stored a
//! rule and then failed is found again, and taken over rather than made twice.

use serde_json::{json, Value};

use super::otlp::{CONSECUTIVE_FAILURES, MONITOR_ID_ATTRIBUTE};

/// How many failed runs in a row fire the rule.
pub const FAILED_RUNS: i64 = 2;
/// Which synthetic monitor a rule belongs to, on the rule itself.
pub const OWNER_LABEL: &str = "struct_synthetic_monitor_id";
const PREFIX: &str = "Synthetic monitor: ";
const MAX_NAME: usize = 255;
/// The cadences a condition can have, and how many of them a window may span.
const CADENCES: [(i64, &str); 6] = [
    (60, "1m"),
    (300, "5m"),
    (900, "15m"),
    (3600, "1h"),
    (7200, "2h"),
    (21600, "6h"),
];
const WINDOW_CADENCES: i64 = 12;
const HEADLINE_REST: &str = " has failed {value} runs in a row";
use struct_ql::presentation::{HEADLINE_MAX, SUBJECT_MAX};

/// Two intervals: long enough to hold the newest run's count, short enough that a count goes
/// stale soon after runs stop.
pub fn window_seconds(interval_seconds: i64) -> i64 {
    2 * interval_seconds
}

/// The shortest cadence the window allows: a window spans at most 12 cadences.
pub fn cadence(window_seconds: i64) -> &'static str {
    CADENCES
        .iter()
        .find(|(seconds, _)| seconds * WINDOW_CADENCES >= window_seconds)
        .map_or(CADENCES[CADENCES.len() - 1].1, |(_, name)| name)
}

fn duration(seconds: i64) -> String {
    if seconds % 3600 == 0 {
        format!("{}h", seconds / 3600)
    } else if seconds % 60 == 0 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

/// The rule's name.
pub fn rule_name(name: &str) -> String {
    format!("{PREFIX}{name}").chars().take(MAX_NAME).collect()
}

/// `name` as a headline template shows it, in at most `limit` characters: each brace doubled, and
/// cut between two characters of the name, never inside a doubled brace.
fn in_headline(name: &str, limit: usize) -> String {
    let mut out = String::new();
    for character in name.chars() {
        let piece: String = if matches!(character, '{' | '}') {
            [character, character].iter().collect()
        } else {
            character.to_string()
        };
        if out.chars().count() + piece.chars().count() > limit {
            break;
        }
        out.push_str(&piece);
    }
    out
}

/// The condition document: the newest run's count of failed runs in a row, at least
/// [`FAILED_RUNS`].
pub fn condition(monitor_id: &str, name: &str, interval_seconds: i64) -> Value {
    let window = window_seconds(interval_seconds);
    json!({
        "version": "struct-condition/1",
        "kind": "monitor",
        "queries": [{
            "name": "A",
            "signal": "metrics",
            "filter": format!("resource.{MONITOR_ID_ATTRIBUTE} = '{monitor_id}'"),
            "metric": {"metric": CONSECUTIVE_FAILURES, "time": "latest", "space": "max"},
        }],
        "window": duration(window),
        "cadence": cadence(window),
        "detect": {"kind": "threshold", "on": "A", "op": ">=", "value": FAILED_RUNS},
        "presentation": {
            "headline": format!(
                "{}{HEADLINE_REST}",
                in_headline(name, HEADLINE_MAX - HEADLINE_REST.chars().count())
            ),
            "subject": name.chars().take(SUBJECT_MAX).collect::<String>(),
        },
    })
}

/// The rule's source, as a monitor create or update sends it.
pub fn source_config(monitor_id: &str, name: &str, interval_seconds: i64) -> Value {
    json!({"condition": condition(monitor_id, name, interval_seconds), "preset": null})
}

/// The rule's description.
pub fn description() -> String {
    format!(
        "Fires when its synthetic monitor has failed {FAILED_RUNS} runs in a row. Its name, its \
         condition and whether it is on follow the synthetic monitor."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_two_intervals_and_the_cadence_the_shortest_it_allows() {
        assert_eq!(
            [60, 300, 900, 3600].map(|i| (duration(window_seconds(i)), cadence(window_seconds(i)))),
            [
                ("2m".to_owned(), "1m"),
                ("10m".to_owned(), "1m"),
                ("30m".to_owned(), "5m"),
                ("2h".to_owned(), "15m")
            ]
        );
    }

    #[test]
    fn the_condition_reads_the_latest_count_of_one_synthetic_monitor() {
        let condition = condition("mon-1", "Checkout {api}", 300);
        assert_eq!(
            condition["queries"][0]["filter"],
            "resource.struct.synthetic.monitor_id = 'mon-1'"
        );
        assert_eq!(
            condition["queries"][0]["metric"]["metric"],
            "synthetic.monitor.consecutive_failures"
        );
        assert_eq!(condition["detect"]["value"], 2);
        assert_eq!(
            condition["presentation"]["headline"],
            "Checkout {{api}} has failed {value} runs in a row"
        );
        assert_eq!(rule_name("checkout"), "Synthetic monitor: checkout");
    }
}
