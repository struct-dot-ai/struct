//! Validate a check's result value and group count.

/// A check holds at most this many groups.
pub const MAX_RESULT_GROUPS: usize = 1000;

/// `MonitorResultError`'s text for a value that isn't a finite number.
pub const NOT_FINITE: &str = "Monitor query must return a finite numeric value or NULL.";

/// `finite_value`: `None` stays absent; a non-finite number is refused.
pub fn finite_value(value: Option<f64>) -> Result<Option<f64>, String> {
    match value {
        None => Ok(None),
        Some(v) if v.is_finite() => Ok(Some(v)),
        Some(_) => Err(NOT_FINITE.to_string()),
    }
}
