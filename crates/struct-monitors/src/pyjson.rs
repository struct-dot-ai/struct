//! Python-compatible JSON encoding, rounding, numeric equality and truthiness for stored values
//! and stable digests. Encoding uses compact separators with configurable key sorting and ASCII
//! escaping.

use struct_ql::json::Json;
use struct_ql::pyfmt::float_repr;

/// `json.dumps(value, separators=(",", ":"), sort_keys=sort_keys, ensure_ascii=ensure_ascii)`.
/// Floats are `float.__repr__` (`1e-07`, `1e+16`); `NaN` and the infinities as Python writes them.
pub fn dumps(value: &Json, sort_keys: bool, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_value(&mut out, value, sort_keys, ensure_ascii);
    out
}

fn write_value(out: &mut String, value: &Json, sort_keys: bool, ensure_ascii: bool) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Int(i) => out.push_str(&i.to_string()),
        Json::Float(f) => out.push_str(&float_json(*f)),
        Json::Str(s) => write_str(out, s, ensure_ascii),
        Json::Array(items) => {
            out.push('[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                write_value(out, item, sort_keys, ensure_ascii);
            }
            out.push(']');
        }
        Json::Object(items) => {
            let mut entries: Vec<&(String, Json)> = items.iter().collect();
            if sort_keys {
                entries.sort_by(|a, b| a.0.cmp(&b.0));
            }
            out.push('{');
            for (n, (key, item)) in entries.into_iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                write_str(out, key, ensure_ascii);
                out.push(':');
                write_value(out, item, sort_keys, ensure_ascii);
            }
            out.push('}');
        }
    }
}

/// `json`'s `floatstr`: `repr`, or `NaN`, `Infinity`, `-Infinity`.
pub fn float_json(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f == f64::INFINITY {
        "Infinity".into()
    } else if f == f64::NEG_INFINITY {
        "-Infinity".into()
    } else {
        float_repr(f)
    }
}

/// `encode_basestring` (`ensure_ascii=False`) or `encode_basestring_ascii` (`True`).
pub fn write_str(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ensure_ascii && !(' '..='~').contains(&c) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `json.dumps(s, ensure_ascii=True)` of a string.
pub fn dumps_str_ascii(s: &str) -> String {
    let mut out = String::new();
    write_str(&mut out, s, true);
    out
}

/// Python's `round(x, ndigits)` for a float: the float nearest the exact value rounded half to even
/// at `10^-ndigits`.
pub fn round_float(x: f64, ndigits: i64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    // CPython's NDIGITS_MAX and NDIGITS_MIN for doubles.
    if ndigits > 323 {
        return x;
    }
    if ndigits < -308 {
        return 0.0 * x;
    }
    if ndigits >= 0 {
        let places = usize::try_from(ndigits).unwrap_or(0);
        return format!("{x:.places$}").parse().unwrap_or(x);
    }
    // ndigits < 0: round to `sig` significant digits of the exact value.
    let exponent = decimal_exponent(x);
    let sig = exponent + 1 + ndigits;
    if sig <= 0 {
        if sig == 0 {
            // |x| is below 10^k; it rounds up to 10^k only past the half.
            let k = -ndigits;
            let unit: f64 = format!("1e{k}").parse().unwrap_or(f64::INFINITY);
            let half: f64 = format!("5e{}", k - 1).parse().unwrap_or(f64::INFINITY);
            if x.abs() > half {
                return unit.copysign(x);
            }
        }
        return 0.0 * x;
    }
    let digits = usize::try_from(sig - 1).unwrap_or(0);
    format!("{x:.digits$e}").parse().unwrap_or(x)
}

/// The exponent of `x` in scientific notation (`floor(log10(|x|))` of the exact value).
fn decimal_exponent(x: f64) -> i64 {
    let text = format!("{x:e}");
    text.split_once('e')
        .and_then(|(_, e)| e.parse().ok())
        .unwrap_or(0)
}

/// Python's `round(n, ndigits)` for an int: unchanged for `ndigits >= 0`, else half to even.
pub fn round_int(n: i128, ndigits: i64) -> i128 {
    if ndigits >= 0 {
        return n;
    }
    let Ok(k) = u32::try_from(-ndigits) else {
        return 0;
    };
    let Some(unit) = 10i128.checked_pow(k) else {
        return 0;
    };
    let q = n.div_euclid(unit);
    let r = n.rem_euclid(unit);
    let twice = r.saturating_mul(2);
    let q = if twice > unit || (twice == unit && q % 2 != 0) {
        q + 1
    } else {
        q
    };
    q.saturating_mul(unit)
}

/// A JSON number (or bool, which Python counts as an int) as a float, for comparisons.
pub fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Int(i) => Some(*i as f64),
        Json::Float(f) => Some(*f),
        Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// Python's `==` between two JSON values: ints, floats and bools compare as numbers (`1 == 1.0 ==
/// True`), objects ignore key order.
pub fn py_eq(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Null, Json::Null) => true,
        (Json::Str(x), Json::Str(y)) => x == y,
        (Json::Int(x), Json::Int(y)) => x == y,
        (Json::Array(x), Json::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q))
        }
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len()
                && x.iter().all(|(k, v)| {
                    y.iter()
                        .find(|(k2, _)| k2 == k)
                        .is_some_and(|(_, v2)| py_eq(v, v2))
                })
        }
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => numbers_equal(a, b, x, y),
            _ => false,
        },
    }
}

fn numbers_equal(a: &Json, b: &Json, x: f64, y: f64) -> bool {
    // An int against a float compares exactly in Python; through f64 that holds for every int an
    // f64 holds exactly, which is every int this crate compares.
    match (a, b) {
        (Json::Int(i), Json::Float(f)) | (Json::Float(f), Json::Int(i)) => {
            f.fract() == 0.0 && f.is_finite() && (*f as i128) == *i
        }
        _ => x == y,
    }
}

/// Python's truthiness of a JSON value.
pub fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(b) => *b,
        Json::Int(i) => *i != 0,
        Json::Float(f) => *f != 0.0,
        Json::Str(s) => !s.is_empty(),
        Json::Array(items) => !items.is_empty(),
        Json::Object(items) => !items.is_empty(),
    }
}

/// `dict.get(key)` on a JSON value that may not be an object (`None` then, as Python's `(x or {})`).
pub fn get<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
    value.get(key)
}

/// A JSON object from pairs, keeping their order.
pub fn object(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// `{**a, **b}` at the top level: `b`'s keys replace `a`'s in place, new ones go last. A non-object
/// `a` reads as `{}`, as PostgreSQL's `coalesce(details, '{}') || patch` does for a null.
pub fn merge(a: &Json, b: &Json) -> Json {
    let mut items: Vec<(String, Json)> = match a {
        Json::Object(items) => items.clone(),
        _ => Vec::new(),
    };
    if let Json::Object(patch) = b {
        for (key, value) in patch {
            match items.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = value.clone(),
                None => items.push((key.clone(), value.clone())),
            }
        }
    }
    Json::Object(items)
}

/// An optional float as JSON (`None` is null).
pub fn opt_float(value: Option<f64>) -> Json {
    value.map_or(Json::Null, Json::Float)
}

/// An optional string as JSON.
pub fn opt_str(value: Option<&str>) -> Json {
    value.map_or(Json::Null, |s| Json::Str(s.to_string()))
}

/// Python's `str()` of a JSON value as `json.loads` gives it: a string as itself, `True`, `None`,
/// a float's repr; containers as `dumps` writes them (Python would print a repr there).
pub fn py_str(value: &Json) -> String {
    match value {
        Json::Str(s) => s.clone(),
        Json::Bool(true) => "True".into(),
        Json::Bool(false) => "False".into(),
        Json::Null => "None".into(),
        Json::Int(i) => i.to_string(),
        Json::Float(f) => float_repr(*f),
        other => dumps(other, false, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_is_pythons() {
        assert_eq!(round_float(2.5, 0), 2.0);
        assert_eq!(round_float(3.5, 0), 4.0);
        assert_eq!(round_float(0.25, 1), 0.2);
        assert_eq!(round_float(1250.4, -2), 1300.0);
        assert_eq!(round_float(1250.0, -2), 1200.0);
        assert_eq!(round_float(600.0, -3), 1000.0);
        assert_eq!(round_float(400.0, -3), 0.0);
        assert_eq!(round_float(12.3456, 2), 12.35);
        assert_eq!(round_int(12350, -2), 12400);
        assert_eq!(round_int(12250, -2), 12200);
        assert_eq!(round_int(-12350, -2), -12400);
        assert_eq!(round_int(7, 3), 7);
    }

    #[test]
    fn dumps_follows_python() {
        let doc = Json::parse(r#"{"b":1,"a":[1.0,1e-07,"é\n\u0001"],"c":null}"#).unwrap();
        assert_eq!(
            dumps(&doc, true, true),
            "{\"a\":[1.0,1e-07,\"\\u00e9\\n\\u0001\"],\"b\":1,\"c\":null}"
        );
        assert_eq!(
            dumps(&doc, false, false),
            "{\"b\":1,\"a\":[1.0,1e-07,\"é\\n\\u0001\"],\"c\":null}"
        );
        assert_eq!(dumps_str_ascii("😀"), "\"\\ud83d\\ude00\"");
    }

    #[test]
    fn equality_is_pythons() {
        assert!(py_eq(&Json::Int(1), &Json::Float(1.0)));
        assert!(py_eq(&Json::Bool(true), &Json::Int(1)));
        assert!(!py_eq(&Json::Str("1".into()), &Json::Int(1)));
        let a = Json::parse(r#"{"x":1,"y":[2]}"#).unwrap();
        let b = Json::parse(r#"{"y":[2.0],"x":1.0}"#).unwrap();
        assert!(py_eq(&a, &b));
    }
}
