//! Rows of a query document's reads, typed as the hosted API's ClickHouse client returns them.
//!
//! The reads ask for `JSONCompactEachRowWithNamesAndTypes`: the column names, then their
//! ClickHouse types, then each row. Each value is read by its column's type into the value the
//! query engine expects: integers of any width exactly, floats with their NaN and infinities,
//! decimals as text with their scale, times to the microsecond (digits past the sixth dropped, as
//! the client drops them), arrays, maps and named tuples in order. [`OUTPUT_SETTINGS`] makes
//! ClickHouse write each of them unambiguously.

use struct_ql::{Json, Row, RowValue, Timestamp};

/// The output settings the typed reads are sent with. They change how values are written in the
/// answer, nothing else.
pub const OUTPUT_SETTINGS: [(&str, &str); 6] = [
    // Integers of 64 bits and more as text, so none is read through a float.
    ("output_format_json_quote_64bit_integers", "1"),
    // NaN and the infinities as text, where JSON has no number for them.
    ("output_format_json_quote_denormals", "1"),
    // A decimal as text with every digit of its scale, as the client's `Decimal` keeps them.
    ("output_format_json_quote_decimals", "1"),
    ("output_format_decimal_trailing_zeros", "1"),
    // Times in UTC, whatever the server's time zone.
    ("date_time_output_format", "iso"),
    ("output_format_json_named_tuples_as_objects", "1"),
];

/// A ClickHouse type, as far as the reads need it.
#[derive(Clone, Debug, PartialEq)]
enum Type {
    Int,
    Float,
    Bool,
    Text,
    Bytes,
    Decimal,
    Time,
    Nothing,
    Nullable(Box<Type>),
    Array(Box<Type>),
    Map(Box<Type>, Box<Type>),
    /// Named elements (read as a map), or unnamed (read as a list).
    Tuple(Vec<(Option<String>, Type)>),
}

/// The type's arguments, split at the top level's commas.
fn arguments(text: &str) -> Vec<&str> {
    let (mut depth, mut quoted, mut start) = (0usize, false, 0usize);
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'\'' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => depth = depth.saturating_sub(1),
            b',' if !quoted && depth == 0 => {
                out.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(text[start..].trim());
    out
}

fn parse_type(text: &str) -> Result<Type, String> {
    let text = text.trim();
    let (name, inner) = match text.find('(') {
        Some(open) if text.ends_with(')') => (&text[..open], Some(&text[open + 1..text.len() - 1])),
        _ => (text, None),
    };
    let one = |inner: Option<&str>| -> Result<Type, String> {
        parse_type(inner.ok_or_else(|| format!("{text} names no type"))?)
    };
    Ok(match name {
        "Nullable" => Type::Nullable(Box::new(one(inner)?)),
        "LowCardinality" => one(inner)?,
        "SimpleAggregateFunction" => {
            let args = arguments(inner.unwrap_or(""));
            parse_type(args.get(1).ok_or_else(|| format!("{text} names no type"))?)?
        }
        "Array" => Type::Array(Box::new(one(inner)?)),
        "Map" => {
            let args = arguments(inner.unwrap_or(""));
            if args.len() != 2 {
                return Err(format!("{text} is not a map of a key and a value"));
            }
            Type::Map(
                Box::new(parse_type(args[0])?),
                Box::new(parse_type(args[1])?),
            )
        }
        "Tuple" => Type::Tuple(
            arguments(inner.unwrap_or(""))
                .into_iter()
                .map(|element| {
                    // `name Type` for a named element; a type never holds a space before its `(`.
                    match element.split_once(' ') {
                        Some((name, kind))
                            if !name.contains('(') && name.chars().all(|c| c != '\'') =>
                        {
                            let name = name.trim_matches('`').to_string();
                            Ok((Some(name), parse_type(kind)?))
                        }
                        _ => Ok((None, parse_type(element)?)),
                    }
                })
                .collect::<Result<_, String>>()?,
        ),
        "UInt8" | "UInt16" | "UInt32" | "UInt64" | "UInt128" | "UInt256" | "Int8" | "Int16"
        | "Int32" | "Int64" | "Int128" | "Int256" => Type::Int,
        "Float32" | "Float64" | "BFloat16" => Type::Float,
        "Bool" => Type::Bool,
        "String" | "UUID" | "IPv4" | "IPv6" | "Enum8" | "Enum16" | "Enum" => Type::Text,
        "FixedString" => Type::Bytes,
        "Decimal" | "Decimal32" | "Decimal64" | "Decimal128" | "Decimal256" => Type::Decimal,
        "DateTime" | "DateTime64" => Type::Time,
        "Nothing" => Type::Nothing,
        other => return Err(format!("a column of type {other} is not read here")),
    })
}

/// What a value of `kind` is, in words made from the parsed type alone: the answer's text of a type
/// can name an enum's labels.
fn described(kind: &Type) -> String {
    match kind {
        Type::Int => "an integer".into(),
        Type::Float => "a number".into(),
        Type::Bool => "a boolean".into(),
        Type::Text => "a string".into(),
        Type::Bytes => "a fixed string".into(),
        Type::Decimal => "a decimal".into(),
        Type::Time => "a time".into(),
        Type::Nothing => "nothing".into(),
        Type::Nullable(inner) => format!("{} or null", described(inner)),
        Type::Array(_) => "an array".into(),
        Type::Map(_, _) => "a map".into(),
        Type::Tuple(_) => "a tuple".into(),
    }
}

/// A time ClickHouse wrote with `date_time_output_format=iso`, to the microsecond, rounded down as
/// the client rounds it.
fn time(text: &str) -> Option<Timestamp> {
    let body = text.strip_suffix('Z')?;
    let (whole, fraction) = body.split_once('.').unwrap_or((body, ""));
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let at = chrono::NaiveDateTime::parse_from_str(whole, "%Y-%m-%dT%H:%M:%S").ok()?;
    let micros: i64 = fraction
        .chars()
        .chain("000000".chars())
        .take(6)
        .collect::<String>()
        .parse()
        .ok()?;
    let seconds = at.and_utc().timestamp();
    Timestamp::from_unix_micros(seconds * 1_000_000 + micros)
}

fn number_text(value: &Json) -> Option<String> {
    match value {
        Json::Int(n) => Some(n.to_string()),
        Json::Float(f) => Some(struct_ql::pyfmt::float_repr(*f)),
        Json::Str(s) => Some(s.clone()),
        _ => None,
    }
}

/// `value` read as a value of `kind`; `None` when it is not one. What fails is named by its column
/// and type ([`typed_rows`]), never quoted: a value can be what the read asked for.
fn read(kind: &Type, value: &Json) -> Option<RowValue> {
    Some(match kind {
        Type::Nullable(inner) => match value {
            Json::Null => RowValue::Null,
            other => read(inner, other)?,
        },
        Type::Nothing => RowValue::Null,
        Type::Int => match value {
            Json::Int(n) => RowValue::Int(*n),
            Json::Str(s) => RowValue::Int(s.parse::<i128>().ok()?),
            _ => return None,
        },
        Type::Float => match value {
            Json::Float(f) => RowValue::Float(*f),
            Json::Int(n) => RowValue::Float(*n as f64),
            Json::Str(s) => RowValue::Float(match s.trim_start_matches('+') {
                "nan" | "-nan" => f64::NAN,
                "inf" => f64::INFINITY,
                "-inf" => f64::NEG_INFINITY,
                other => other.parse().ok()?,
            }),
            _ => return None,
        },
        Type::Bool => RowValue::Bool(value.as_bool()?),
        Type::Text => RowValue::Str(value.as_str()?.to_owned()),
        Type::Bytes => RowValue::Bytes(value.as_str()?.as_bytes().to_vec()),
        Type::Decimal => RowValue::Decimal(number_text(value)?),
        Type::Time => RowValue::DateTime(time(value.as_str()?)?),
        Type::Array(inner) => RowValue::Array(
            value
                .as_array()?
                .iter()
                .map(|item| read(inner, item))
                .collect::<Option<_>>()?,
        ),
        Type::Map(_, inner) => RowValue::Map(
            value
                .as_object()?
                .iter()
                .map(|(key, item)| Some((key.clone(), read(inner, item)?)))
                .collect::<Option<_>>()?,
        ),
        Type::Tuple(elements) => match value {
            Json::Object(object) if elements.iter().all(|(name, _)| name.is_some()) => {
                RowValue::Map(
                    elements
                        .iter()
                        .map(|(name, kind)| {
                            let name = name.clone().unwrap_or_default();
                            let item = object
                                .iter()
                                .find(|(key, _)| *key == name)
                                .map(|(_, item)| item)?;
                            Some((name, read(kind, item)?))
                        })
                        .collect::<Option<_>>()?,
                )
            }
            Json::Array(items) if items.len() == elements.len() => RowValue::Array(
                elements
                    .iter()
                    .zip(items)
                    .map(|((_, kind), item)| read(kind, item))
                    .collect::<Option<_>>()?,
            ),
            _ => return None,
        },
    })
}

/// The rows of an answer in `JSONCompactEachRowWithNamesAndTypes`.
///
/// A failure names the line or the row, and a row's column and its type: no text quotes a value,
/// since a value can be what the read asked for.
pub fn typed_rows(answer: &str) -> Result<Vec<Row>, String> {
    let mut lines = answer.lines().filter(|line| !line.trim().is_empty());
    let list = |line: &str, what: &str| -> Result<Vec<Json>, String> {
        match Json::parse(line) {
            Ok(Json::Array(items)) => Ok(items),
            _ => Err(format!("{what} is not a JSON list")),
        }
    };
    let header = |line: Option<&str>, what: &str| -> Result<Vec<String>, String> {
        list(line.ok_or("the answer has no header")?, what)?
            .into_iter()
            .map(|item| match item {
                Json::Str(text) => Ok(text),
                _ => Err(format!("an item of {what} is not a name")),
            })
            .collect()
    };
    let names = header(lines.next(), "the answer's line of names")?;
    let kinds = header(lines.next(), "the answer's line of types")?
        .iter()
        .map(|kind| parse_type(kind))
        .collect::<Result<Vec<_>, _>>()?;
    if names.len() != kinds.len() {
        return Err("the answer's names and types differ in number".into());
    }
    lines
        .enumerate()
        .map(|(index, line)| {
            let number = index + 1;
            let values = list(line, &format!("row {number}"))?;
            if values.len() != names.len() {
                return Err(format!(
                    "row {number} has {} values for {} columns",
                    values.len(),
                    names.len()
                ));
            }
            Ok(Row::new(
                names
                    .iter()
                    .zip(&kinds)
                    .zip(&values)
                    .map(|((name, kind), value)| {
                        let value = read(kind, value).ok_or_else(|| {
                            format!(
                                "row {number}: the column {name} does not hold {}",
                                described(kind)
                            )
                        })?;
                        Ok((name.clone(), value))
                    })
                    .collect::<Result<_, String>>()?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_column_is_read_by_its_type() {
        let answer = concat!(
            r#"["n","big","f","nan","d","t","s","m","a","tu","none","fx"]"#,
            "\n",
            r#"["UInt64","Int128","Float64","Float64","Decimal(10, 2)","DateTime64(9, 'UTC')","LowCardinality(String)","Map(LowCardinality(String), String)","Array(Nullable(Int32))","Tuple(a UInt8, b String)","Nullable(String)","FixedString(2)"]"#,
            "\n",
            r#"["18446744073709551615","-170141183460469231731687303715884105728",0.1,"nan","1.50","2026-12-03T00:00:01.123456789Z","checkout",{"k":"v"},[1,null],{"a":1,"b":"x"},null,"ab"]"#,
            "\n"
        );
        let rows = typed_rows(answer).unwrap();
        let row = &rows[0];
        assert_eq!(
            row.get("n"),
            Some(&RowValue::Int(18_446_744_073_709_551_615))
        );
        assert_eq!(row.get("big"), Some(&RowValue::Int(i128::MIN)));
        assert_eq!(row.get("f"), Some(&RowValue::Float(0.1)));
        assert!(matches!(row.get("nan"), Some(RowValue::Float(x)) if x.is_nan()));
        assert_eq!(row.get("d"), Some(&RowValue::Decimal("1.50".into())));
        assert_eq!(
            row.get("t"),
            Some(&RowValue::DateTime(
                Timestamp::from_unix_micros(1_796_256_001_123_456).unwrap()
            ))
        );
        assert_eq!(row.get("s"), Some(&RowValue::Str("checkout".into())));
        assert_eq!(
            row.get("m"),
            Some(&RowValue::Map(vec![(
                "k".into(),
                RowValue::Str("v".into())
            )]))
        );
        assert_eq!(
            row.get("a"),
            Some(&RowValue::Array(vec![RowValue::Int(1), RowValue::Null]))
        );
        assert_eq!(
            row.get("tu"),
            Some(&RowValue::Map(vec![
                ("a".into(), RowValue::Int(1)),
                ("b".into(), RowValue::Str("x".into()))
            ]))
        );
        assert_eq!(row.get("none"), Some(&RowValue::Null));
        assert_eq!(row.get("fx"), Some(&RowValue::Bytes(b"ab".to_vec())));
    }

    #[test]
    fn a_type_this_reader_does_not_know_is_refused() {
        let answer = "[\"d\"]\n[\"Date\"]\n[\"2026-12-03\"]\n";
        assert!(typed_rows(answer).unwrap_err().contains("Date"));
    }

    #[test]
    fn a_row_that_can_t_be_read_is_named_by_its_column_and_type_never_its_values() {
        let header =
            "[\"service\",\"n\",\"at\"]\n[\"String\",\"UInt64\",\"DateTime64(9, 'UTC')\"]\n";
        let failed = |rows: &str| typed_rows(&format!("{header}{rows}")).unwrap_err();
        let ok = "[\"SECRET\",\"1\",\"2026-12-03T00:00:01Z\"]\n";
        assert_eq!(
            failed(&format!(
                "{ok}[\"SECRET\",\"SECRET\",\"2026-12-03T00:00:01Z\"]\n"
            )),
            "row 2: the column n does not hold an integer"
        );
        assert_eq!(
            failed("[\"SECRET\",\"1\",\"SECRET\"]\n"),
            "row 1: the column at does not hold a time"
        );
        assert_eq!(
            failed("[\"SECRET\",\"1\"]\n"),
            "row 1 has 2 values for 3 columns"
        );
        assert_eq!(failed("[\"SECRET\", 1\n"), "row 1 is not a JSON list");
        assert_eq!(failed("{\"SECRET\": 1}\n"), "row 1 is not a JSON list");
        // An enum's labels are in the type's text, not in what a failure says of it.
        let labelled = "[\"e\"]\n[\"Enum8('SECRET' = 1)\"]\n[null]\n";
        assert_eq!(
            typed_rows(labelled).unwrap_err(),
            "row 1: the column e does not hold a string"
        );
    }
}
