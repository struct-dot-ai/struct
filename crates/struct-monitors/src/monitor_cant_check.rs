//! Classify who can fix a `monitor.cant_check` error. The dispatcher decides whom to notify.

use crate::monitor_check_retry::query_error_text;

pub const STRUCT: &str = "struct";
pub const AUTHOR: &str = "author";

fn digits_then(text: &str, allow_dot: bool) -> Option<&str> {
    let end = text
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || (allow_dot && *c == '.')))
        .map_or(text.len(), |(i, _)| i);
    (end > 0).then(|| text.get(end..)).flatten()
}

/// `the condition used its whole [\d.]+ s time budget` at the start.
fn time_budget(text: &str) -> bool {
    text.strip_prefix("the condition used its whole ")
        .and_then(|rest| digits_then(rest, true))
        .is_some_and(|rest| rest.starts_with(" s time budget"))
}

/// `the condition returned \d+ groups, over the \d+-group limit` at the start.
fn group_limit(text: &str) -> bool {
    text.strip_prefix("the condition returned ")
        .and_then(|rest| digits_then(rest, false))
        .and_then(|rest| rest.strip_prefix(" groups, over the "))
        .and_then(|rest| digits_then(rest, false))
        .is_some_and(|rest| rest.starts_with("-group limit"))
}

/// `cant_check_cause(error)`: `author` for the time budget and the group limit, else `struct`.
pub fn cant_check_cause(error: Option<&str>) -> &'static str {
    let text = query_error_text(error.unwrap_or(""));
    if time_budget(text) || group_limit(text) {
        AUTHOR
    } else {
        STRUCT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_and_the_group_limit_are_the_authors() {
        assert_eq!(
            cant_check_cause(Some(
                "a query failed: the condition used its whole 60 s time budget; x"
            )),
            AUTHOR
        );
        assert_eq!(
            cant_check_cause(Some(
                "The condition check failed: the condition returned 1200 groups, over the 1000-group limit; x"
            )),
            AUTHOR
        );
        assert_eq!(
            cant_check_cause(Some("a query failed: Network Error: reset")),
            STRUCT
        );
        assert_eq!(cant_check_cause(None), STRUCT);
    }
}
