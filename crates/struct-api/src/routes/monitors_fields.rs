//! Body fields read as the hosted API reads them, beside [`crate::validation`]'s: literals, and
//! numbers and booleans in the lax forms it accepts (`"120"`, `120.0` and `true` are integers;
//! `"yes"` is true), with the same error types and words.

use serde_json::{json, Map, Value};

use crate::validation::{expected_values, Issues, Path};

/// One of a literal's values (`literal_error` when not).
pub(crate) fn literal(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    allowed: &[&str],
) -> Option<String> {
    if let Value::String(text) = value {
        if allowed.contains(&text.as_str()) {
            return Some(text.clone());
        }
    }
    let expected = expected_values(allowed);
    issues.push(
        "literal_error",
        at,
        format!("Input should be {expected}"),
        value.clone(),
        Some(json!({ "expected": expected })),
    );
    None
}

/// Digits with `_` only between them, and an optional sign: what Python's `int()` reads.
fn int_text(text: &str) -> Option<i128> {
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let value: i128 = digits.replace('_', "").parse().ok()?;
    Some(if negative { -value } else { value })
}

/// An integer in the lax forms the hosted API accepts: a whole number, a number with no fraction,
/// a boolean, or text holding one (spaces around it, `_` between digits, `.0` after it).
pub(crate) fn lax_int(issues: &mut Issues, at: &Path, value: &Value) -> Option<i64> {
    let parsing = |issues: &mut Issues| {
        issues.push(
            "int_parsing",
            at,
            "Input should be a valid integer, unable to parse string as an integer",
            value.clone(),
            None,
        );
        None
    };
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(whole) = number.as_i64() {
                return Some(whole);
            }
            if number.as_u64().is_some() {
                // Larger than this server stores; the hosted API's bounds refuse it too.
                return Some(i64::MAX);
            }
            let float = number.as_f64().unwrap_or(f64::NAN);
            if float.fract() != 0.0 {
                issues.push(
                    "int_from_float",
                    at,
                    "Input should be a valid integer, got a number with a fractional part",
                    value.clone(),
                    None,
                );
                return None;
            }
            if float.abs() >= 9.223_372_036_854_776e18 {
                issues.push(
                    "int_parsing_size",
                    at,
                    "Unable to parse input string as an integer, exceeded maximum size",
                    value.clone(),
                    None,
                );
                return None;
            }
            Some(float as i64)
        }
        Value::String(text) => {
            let trimmed = text.trim();
            let whole = trimmed
                .strip_suffix(".0")
                .filter(|before| !before.is_empty())
                .unwrap_or(trimmed);
            match int_text(whole) {
                Some(n) => Some(n.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64),
                None => parsing(issues),
            }
        }
        other => {
            issues.push(
                "int_type",
                at,
                "Input should be a valid integer",
                other.clone(),
                None,
            );
            None
        }
    }
}

/// A float in the lax forms the hosted API accepts: a number, a boolean, or text holding one.
pub(crate) fn lax_float(issues: &mut Issues, at: &Path, value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => match text.trim().replace('_', "").parse::<f64>() {
            Ok(n) if !text.trim().is_empty() => Some(n),
            _ => {
                issues.push(
                    "float_parsing",
                    at,
                    "Input should be a valid number, unable to parse string as a number",
                    value.clone(),
                    None,
                );
                None
            }
        },
        other => {
            issues.push(
                "float_type",
                at,
                "Input should be a valid number",
                other.clone(),
                None,
            );
            None
        }
    }
}

/// A boolean in the lax forms the hosted API accepts: `true`, `false`, `0`, `1`, and text such as
/// `yes`, `off`, `t` or `0`.
pub(crate) fn lax_bool(issues: &mut Issues, at: &Path, value: &Value) -> Option<bool> {
    let parsed = match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => None,
        },
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    };
    if parsed.is_none() {
        let (kind, msg) = match value {
            Value::Number(_) | Value::String(_) => (
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            ),
            _ => ("bool_type", "Input should be a valid boolean"),
        };
        issues.push(kind, at, msg, value.clone(), None);
    }
    parsed
}

/// A whole number's bounds, checked after its type: `greater_than_equal` and `less_than_equal`.
pub(crate) fn int_bounds(
    issues: &mut Issues,
    at: &Path,
    input: &Value,
    number: i64,
    ge: Option<i64>,
    le: Option<i64>,
) -> Option<i64> {
    if let Some(min) = ge.filter(|min| number < *min) {
        issues.push(
            "greater_than_equal",
            at,
            format!("Input should be greater than or equal to {min}"),
            input.clone(),
            Some(json!({ "ge": min })),
        );
        return None;
    }
    if let Some(max) = le.filter(|max| number > *max) {
        issues.push(
            "less_than_equal",
            at,
            format!("Input should be less than or equal to {max}"),
            input.clone(),
            Some(json!({ "le": max })),
        );
        return None;
    }
    // A field the hosted API leaves unbounded takes any integer; this server stores 64 bits, so it
    // refuses one past them rather than save another number.
    if le.is_none() && number == i64::MAX && past_64_bits(input) {
        issues.push(
            "less_than_equal",
            at,
            format!("Input should be less than or equal to {}", i64::MAX),
            input.clone(),
            Some(json!({ "le": i64::MAX })),
        );
        return None;
    }
    Some(number)
}

/// Whether a lax integer's input is larger than 64 bits hold (`lax_int` reads it as `i64::MAX`).
fn past_64_bits(input: &Value) -> bool {
    match input {
        Value::Number(number) => {
            number.as_i64().is_none()
                && (number.as_u64().is_some() || number.as_f64().is_some_and(|f| f > 0.0))
        }
        Value::String(text) => {
            let trimmed = text.trim();
            let whole = trimmed
                .strip_suffix(".0")
                .filter(|before| !before.is_empty())
                .unwrap_or(trimmed);
            int_text(whole).is_some_and(|n| n > i128::from(i64::MAX))
        }
        _ => false,
    }
}

/// An object field (`dict_type` when not).
pub(crate) fn dict<'a>(
    issues: &mut Issues,
    at: &Path,
    value: &'a Value,
) -> Option<&'a Map<String, Value>> {
    match value {
        Value::Object(map) => Some(map),
        other => {
            issues.push(
                "dict_type",
                at,
                "Input should be a valid dictionary",
                other.clone(),
                None,
            );
            None
        }
    }
}

/// A field that may be absent or null: `Some(None)` then, `None` when its value was refused.
pub(crate) fn optional<'a, T>(
    object: &'a Map<String, Value>,
    root: &Path,
    alias: &str,
    name: &str,
    read: impl FnOnce(&Path, &'a Value) -> Option<T>,
) -> Option<Option<T>> {
    match crate::validation::field(object, alias, name) {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => read(&root.key(key), value).map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_are_read_in_the_lax_forms() {
        let at = Path::body().key("x");
        let mut issues = Issues::new();
        for (value, expected) in [
            (json!(120), 120),
            (json!(" 120 "), 120),
            (json!("120.0"), 120),
            (json!("1_000"), 1000),
            (json!("+7"), 7),
            (json!(true), 1),
            (json!(60.0), 60),
        ] {
            assert_eq!(lax_int(&mut issues, &at, &value), Some(expected), "{value}");
        }
        assert!(issues.is_empty());
        for (value, kind) in [
            (json!("abc"), "int_parsing"),
            (json!("120.5"), "int_parsing"),
            (json!(1.5), "int_from_float"),
            (json!([1]), "int_type"),
            (json!(1e20), "int_parsing_size"),
        ] {
            let mut issues = Issues::new();
            assert_eq!(lax_int(&mut issues, &at, &value), None);
            assert_eq!(issues.into_vec()[0].kind, kind, "{value}");
        }
    }

    #[test]
    fn an_unbounded_integer_past_64_bits_is_refused_not_saved_as_another() {
        let at = Path::body().key("repeatIntervalSeconds");
        for value in [
            json!(9_223_372_036_854_775_808_u64),
            json!("9223372036854775808"),
            json!(" 18446744073709551615.0 "),
        ] {
            let mut issues = Issues::new();
            let read = lax_int(&mut issues, &at, &value).unwrap();
            assert_eq!(
                int_bounds(&mut issues, &at, &value, read, Some(60), None),
                None,
                "{value}"
            );
            let issue = &issues.into_vec()[0];
            assert_eq!(issue.kind, "less_than_equal");
            assert_eq!(
                issue.msg,
                "Input should be less than or equal to 9223372036854775807"
            );
            assert_eq!(issue.input, value);
        }
        let mut issues = Issues::new();
        let largest = json!(i64::MAX);
        assert_eq!(
            int_bounds(&mut issues, &at, &largest, i64::MAX, Some(60), None),
            Some(i64::MAX)
        );
        assert!(issues.is_empty());
    }

    #[test]
    fn booleans_and_literals_are_read_as_the_hosted_api_reads_them() {
        let at = Path::body().key("x");
        let mut issues = Issues::new();
        assert_eq!(lax_bool(&mut issues, &at, &json!("yes")), Some(true));
        assert_eq!(lax_bool(&mut issues, &at, &json!(0)), Some(false));
        assert_eq!(lax_bool(&mut issues, &at, &json!(2)), None);
        assert_eq!(literal(&mut issues, &at, &json!("c"), &["a", "b"]), None);
        let problems = issues.into_vec();
        assert_eq!(problems[0].kind, "bool_parsing");
        assert_eq!(problems[1].msg, "Input should be 'a' or 'b'");
    }
}
