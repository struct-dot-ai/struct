use std::collections::BTreeSet;

use crate::clock::Wall;
use crate::logline::iso;
use crate::model::PolledHold;
use crate::polled_metrics::{POLLED_METRICS, PROVIDERS};

/// How long a point whose minutes are written but not known stored waits before the next look,
/// when nothing says sooner; also the next look while how far the poll has read is not known.
pub const LANDING_RETRY_SECONDS: f64 = 5.0;

/// Python's `re.escape`: a backslash before each of its special characters.
fn re_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\u{b}\u{c}".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// A PostgreSQL regular expression matching a monitor definition, as text, that names a metric the
/// poll writes for one of `providers`: the name as a whole quoted string (`polled_pattern`).
pub fn polled_pattern<S: AsRef<str>>(providers: &[S]) -> String {
    let wanted: BTreeSet<&str> = providers.iter().map(AsRef::as_ref).collect();
    let names: BTreeSet<&str> = POLLED_METRICS
        .iter()
        .filter(|(cloud, _)| wanted.contains(cloud))
        .map(|(_, name)| *name)
        .collect();
    if names.is_empty() {
        return "$^".to_string(); // matches nothing
    }
    let alternatives: Vec<String> = names.into_iter().map(re_escape).collect();
    format!("[\"']({})\\\\?[\"']", alternatives.join("|"))
}

/// Every cloud the poll writes for.
pub fn all_providers() -> Vec<String> {
    PROVIDERS
        .iter()
        .map(|provider| provider.to_string())
        .collect()
}

/// What a check of a point the poll never read is recorded with.
pub fn poll_overdue_error(point: Wall, read_through: Option<Wall>) -> String {
    let read = match read_through {
        None => "nothing yet".to_string(),
        Some(read_through) => format!("up to {}", iso(read_through)),
    };
    format!(
        "Struct has not read this monitor's cloud metrics for {}: the cloud metric poll has read {read}, and it \
         never reads further back than three hours. This check could not be evaluated. See the cloud connection's \
         metric polling status for the poll's error.",
        iso(point)
    )
}

pub(crate) fn unknown_hold(bound_seconds: f64) -> PolledHold {
    PolledHold {
        pattern: polled_pattern(&all_providers()),
        stored_through: None,
        read_through: None,
        unread: Vec::new(),
        landing_seconds: LANDING_RETRY_SECONDS,
        bound_seconds,
    }
}
