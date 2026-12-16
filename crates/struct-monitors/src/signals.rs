//! Send check logs, metrics and application events. Alerts and the evaluator canary rely on
//! stable names and messages.

use crate::words::Words;

/// A log line's level, as Python's `logging` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

pub const MONITOR_EVALUATOR_CHECKS_TOTAL: &str = "monitor_evaluator_checks_total";
pub const MONITOR_EVALUATOR_SKIPPED_POINTS_TOTAL: &str = "monitor_evaluator_skipped_points_total";
pub const MONITOR_EVALUATOR_LEASE_EXPIRED_TOTAL: &str = "monitor_evaluator_lease_expired_total";
pub const MONITOR_EVALUATOR_ABANDONED_CHECKS_TOTAL: &str =
    "monitor_evaluator_abandoned_checks_total";
pub const MONITOR_EVALUATOR_ABANDONED_STREAK_TOTAL: &str =
    "monitor_evaluator_abandoned_streak_total";
pub const MONITOR_EVALUATOR_WRITEBACK_REFUSED_TOTAL: &str =
    "monitor_evaluator_writeback_refused_total";
pub const MONITOR_EVALUATIONS_TOTAL: &str = "monitor_evaluations_total";
pub const MONITOR_EVALUATION_DURATION_MS: &str = "monitor_evaluation_duration_ms";
pub const MONITOR_EVALUATION_RETRIES_TOTAL: &str = "monitor_evaluation_retries_total";
pub const MONITOR_FIRINGS_TOTAL: &str = "monitor_firings_total";
/// A committed page or all-clear whose transaction owed its delivery row but wrote none
/// (`monitor_evaluator.delivery_owed_missing`; counted by the identifier passed to the check runner
/// and `action`).
pub const MONITOR_EVALUATOR_DELIVERY_OWED_MISSING_TOTAL: &str =
    "monitor_evaluator_delivery_owed_missing_total";

/// The most characters of an exception a line carries ([`exception`]): as much of a failed read as
/// `_query_error` keeps.
pub const EXCEPTION_CHARS: usize = 1000;

/// Format an exception for logging as
/// `Class: text`, cut to [`EXCEPTION_CHARS`] characters. A text that already leads with its class (the
/// PostgreSQL store's `ProgrammingError (42703): …` or `TimeoutError: …`) is kept as it is.
pub fn exception(class: &str, text: &str) -> String {
    let named = text
        .strip_prefix(class)
        .is_some_and(|rest| rest.starts_with(':') || rest.starts_with(" ("));
    let full = if named {
        text.to_string()
    } else {
        format!("{class}: {text}")
    };
    full.chars().take(EXCEPTION_CHARS).collect()
}

/// The evaluator's logger, metrics client and app events. Every method must not fail the check.
pub trait Signals: Send + Sync {
    fn log(&self, level: Level, line: &str);

    /// Log a line with its formatted [`exception`]. Text-only sinks log just the line.
    fn log_exception(&self, level: Level, line: &str, exception: &str) {
        let _ = exception;
        self.log(level, line);
    }

    /// `EvaluatorSignals.count` and `MetricsClient.increment_counter`.
    fn count(&self, metric: &str, attributes: &[(&str, &str)], value: f64);

    /// `MetricsClient.record_histogram`.
    fn histogram(&self, metric: &str, value: f64, attributes: &[(&str, &str)]);

    /// `emit_app_event(name, **attributes)`.
    fn app_event(&self, name: &str, attributes: &[(&str, &str)]);

    /// How the lines name the share of the tables they are about: as the caller says, none by
    /// default.
    fn words(&self) -> Words {
        Words::default()
    }
}

/// A recorded metric: its name, attributes and value.
pub type RecordedCount = (String, Vec<(String, String)>, f64);
/// A recorded app event: its name and attributes.
pub type RecordedEvent = (String, Vec<(String, String)>);

/// `Signals` that keep everything, for tests and replays.
#[derive(Debug, Default)]
pub struct Recorded {
    pub lines: std::sync::Mutex<Vec<(Level, String)>>,
    /// Each line logged with an exception ([`Signals::log_exception`]), and the exception; the line is
    /// in `lines` too.
    pub exceptions: std::sync::Mutex<Vec<(String, String)>>,
    pub counts: std::sync::Mutex<Vec<RecordedCount>>,
    pub events: std::sync::Mutex<Vec<RecordedEvent>>,
    pub words: Words,
}

fn owned(attributes: &[(&str, &str)]) -> Vec<(String, String)> {
    attributes
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

impl Recorded {
    /// The lines logged at `level` that start with `prefix`.
    pub fn lines_starting(&self, prefix: &str) -> Vec<String> {
        self.lines
            .lock()
            .map(|lines| {
                lines
                    .iter()
                    .filter(|(_, l)| l.starts_with(prefix))
                    .map(|(_, l)| l.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The sum of `metric`'s counts whose attributes include every pair of `with`.
    pub fn counted(&self, metric: &str, with: &[(&str, &str)]) -> f64 {
        self.counts
            .lock()
            .map(|counts| {
                counts
                    .iter()
                    .filter(|(m, attrs, _)| {
                        m == metric
                            && with
                                .iter()
                                .all(|(k, v)| attrs.iter().any(|(a, b)| a == k && b == v))
                    })
                    .map(|(_, _, v)| v)
                    .sum()
            })
            .unwrap_or(0.0)
    }
}

impl Signals for Recorded {
    fn log(&self, level: Level, line: &str) {
        if let Ok(mut lines) = self.lines.lock() {
            lines.push((level, line.to_string()));
        }
    }

    fn log_exception(&self, level: Level, line: &str, exception: &str) {
        self.log(level, line);
        if let Ok(mut exceptions) = self.exceptions.lock() {
            exceptions.push((line.to_string(), exception.to_string()));
        }
    }

    fn count(&self, metric: &str, attributes: &[(&str, &str)], value: f64) {
        if value <= 0.0 {
            return;
        }
        if let Ok(mut counts) = self.counts.lock() {
            counts.push((metric.to_string(), owned(attributes), value));
        }
    }

    fn histogram(&self, metric: &str, value: f64, attributes: &[(&str, &str)]) {
        if let Ok(mut counts) = self.counts.lock() {
            counts.push((metric.to_string(), owned(attributes), value));
        }
    }

    fn app_event(&self, name: &str, attributes: &[(&str, &str)]) {
        if let Ok(mut events) = self.events.lock() {
            events.push((name.to_string(), owned(attributes)));
        }
    }

    fn words(&self) -> Words {
        self.words
    }
}
