//! Python's `%`-formatting of the values the evaluator's log lines carry, so each line reads as the
//! Python process writes it: alerts, the canary and people match these lines as text.

use crate::clock::Wall;

/// `datetime.isoformat()` of an aware UTC time: `2026-11-10T22:00:00+00:00`, with six fraction
/// digits only when the time has microseconds.
pub fn iso(wall: Wall) -> String {
    let micros = wall.timestamp_subsec_micros();
    if micros == 0 {
        wall.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        format!("{}.{:06}+00:00", wall.format("%Y-%m-%dT%H:%M:%S"), micros)
    }
}

/// `iso` of an optional time, or Python's `None`.
pub fn iso_or_none(wall: Option<Wall>) -> String {
    wall.map(iso).unwrap_or_else(|| "None".to_string())
}

/// `%s` of a `bool`.
pub fn py_bool(value: bool) -> &'static str {
    if value {
        "True"
    } else {
        "False"
    }
}

/// `%s` of an optional string: the string, or `None`.
pub fn py_opt(value: Option<&str>) -> String {
    value
        .map(str::to_string)
        .unwrap_or_else(|| "None".to_string())
}

/// `%.<decimals>f`, with Python's spelling of the non-finite values.
pub fn py_fixed(value: f64, decimals: usize) -> String {
    if value.is_nan() {
        "nan".to_string()
    } else if value.is_infinite() {
        if value > 0.0 { "inf" } else { "-inf" }.to_string()
    } else {
        format!("{value:.decimals$}")
    }
}

/// `repr()` of a `str`: single quotes unless the text holds a single quote and no double quote.
pub fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `%s` of a `list` of `str`: `['t_alpha', 't_beta']`.
pub fn py_list<S: AsRef<str>>(items: &[S]) -> String {
    let parts: Vec<String> = items.iter().map(|item| py_repr(item.as_ref())).collect();
    format!("[{}]", parts.join(", "))
}

/// `%s` of a `dict` of `str` to a number already formatted: `{'work': 3, 'control': 1}`.
pub fn py_dict<S: AsRef<str>>(items: &[(S, String)]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|(key, value)| format!("{}: {}", py_repr(key.as_ref()), value))
        .collect();
    format!("{{{}}}", parts.join(", "))
}

/// The first `limit` characters (Python's `%.<limit>s` and `[:limit]`).
pub fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn times_read_as_pythons_isoformat() {
        let whole = Utc
            .with_ymd_and_hms(2026, 11, 10, 22, 2, 31)
            .single()
            .unwrap_or_default();
        assert_eq!(iso(whole), "2026-11-10T22:02:31+00:00");
        let fraction = whole + chrono::TimeDelta::microseconds(120);
        assert_eq!(iso(fraction), "2026-11-10T22:02:31.000120+00:00");
        assert_eq!(iso_or_none(None), "None");
    }

    #[test]
    fn values_read_as_pythons_percent_formatting() {
        assert_eq!(py_list::<&str>(&[]), "[]");
        assert_eq!(py_list(&["t_alpha", "t_beta"]), "['t_alpha', 't_beta']");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(
            py_dict(&[("work", "3".to_string()), ("control", "1".to_string())]),
            "{'work': 3, 'control': 1}"
        );
        assert_eq!(
            (py_fixed(150.0, 0), py_fixed(5.25, 1), py_fixed(0.125, 2)),
            ("150".into(), "5.2".into(), "0.12".into())
        );
        assert_eq!((py_bool(true), py_opt(None)), ("True", "None".to_string()));
        assert_eq!(truncate("abcdef", 3), "abc");
    }
}
