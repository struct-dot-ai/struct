//! The values a read carries: its parameters and settings, and the rows it returns.
//!
//! Python's ClickHouse client takes parameters and settings as Python values and returns rows as
//! dicts of typed values (`int`, `float`, `str`, `datetime`, `Decimal`, lists). These enums hold
//! each of them, and the conversions below are Python's (`float()`, `int()`, `str()`, `bool()`).

use crate::pyfmt;
use crate::time::Timestamp;

/// A ClickHouse query parameter's value, as `Params.add` stores it.
#[derive(Clone, Debug, PartialEq)]
pub enum ParamValue {
    Str(String),
    Float(f64),
    Int(i128),
    Array(Vec<ParamValue>),
}

impl ParamValue {
    pub fn str(s: impl Into<String>) -> ParamValue {
        ParamValue::Str(s.into())
    }

    pub fn strs<S: AsRef<str>>(items: &[S]) -> ParamValue {
        ParamValue::Array(
            items
                .iter()
                .map(|s| ParamValue::Str(s.as_ref().to_string()))
                .collect(),
        )
    }

    pub fn floats(items: &[f64]) -> ParamValue {
        ParamValue::Array(items.iter().map(|f| ParamValue::Float(*f)).collect())
    }
}

/// A ClickHouse setting's value.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingValue {
    Int(i64),
    Str(String),
    /// A fractional `max_execution_time` (`ConditionDeadline.query_settings` with milliseconds left).
    Float(f64),
}

/// One value of a result row.
#[derive(Clone, Debug, PartialEq)]
pub enum RowValue {
    Null,
    Bool(bool),
    /// Any integer column (`UInt64`, `Int128`, ...), whatever its width.
    Int(i128),
    Float(f64),
    Str(String),
    /// A `Decimal` column, as `str(Decimal)` writes it.
    Decimal(String),
    DateTime(Timestamp),
    /// A `FixedString` or binary column, as the driver returns `bytes` (a typed record's `BatchSeed`).
    Bytes(Vec<u8>),
    Array(Vec<RowValue>),
    /// A `Map` column, or a named tuple, in order.
    Map(Vec<(String, RowValue)>),
}

/// A result row: its columns by name, in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub columns: Vec<(String, RowValue)>,
}

impl Row {
    pub fn new(columns: Vec<(String, RowValue)>) -> Row {
        Row { columns }
    }

    /// `row.get(name)`.
    pub fn get(&self, name: &str) -> Option<&RowValue> {
        self.columns.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
}

/// Why a Python conversion of a row value would raise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversionError(pub String);

impl RowValue {
    /// `float(value)`: `TypeError`/`ValueError` where Python raises one.
    pub fn py_float(&self) -> Result<f64, ConversionError> {
        match self {
            RowValue::Bool(b) => Ok(f64::from(u8::from(*b))),
            RowValue::Int(i) => Ok(*i as f64),
            RowValue::Float(f) => Ok(*f),
            RowValue::Str(s) => pyfmt::parse_float(s).ok_or_else(|| {
                ConversionError(format!(
                    "could not convert string to float: {}",
                    pyfmt::str_repr(s)
                ))
            }),
            RowValue::Decimal(d) => decimal_to_f64(d),
            RowValue::Null => Err(ConversionError(
                "float() argument must be a string or a real number, not 'NoneType'".into(),
            )),
            RowValue::DateTime(_) => Err(ConversionError(
                "float() argument must be a string or a real number, not 'datetime.datetime'"
                    .into(),
            )),
            RowValue::Array(_) => Err(ConversionError(
                "float() argument must be a string or a real number, not 'list'".into(),
            )),
            RowValue::Map(_) => Err(ConversionError(
                "float() argument must be a string or a real number, not 'dict'".into(),
            )),
            // Python parses bytes as number text; no read here takes a number from bytes.
            RowValue::Bytes(_) => Err(ConversionError(
                "float() of bytes isn't ported: no read takes a number from them".into(),
            )),
        }
    }

    /// `int(value)`: truncates a float or a Decimal, reads integer text.
    pub fn py_int(&self) -> Result<i128, ConversionError> {
        match self {
            RowValue::Bool(b) => Ok(i128::from(*b)),
            RowValue::Int(i) => Ok(*i),
            RowValue::Float(f) => truncated_i128(*f).ok_or_else(|| {
                ConversionError(if f.is_nan() {
                    "cannot convert float NaN to integer".into()
                } else if f.is_infinite() {
                    "cannot convert float infinity to integer".into()
                } else {
                    format!(
                        "int({}) is past 128 bits: Python keeps it exactly, this port refuses it",
                        pyfmt::float_repr(*f)
                    )
                })
            }),
            RowValue::Str(s) => {
                let text = pyfmt::int_text(s).map_err(ConversionError)?;
                text.parse::<i128>().map_err(|_| {
                    ConversionError(format!(
                        "int({}) is {text}, past 128 bits: Python keeps it exactly, this port refuses it",
                        pyfmt::str_repr(s)
                    ))
                })
            }
            RowValue::Decimal(d) => decimal_to_int(d),
            other => Err(ConversionError(format!("int() can't read {other:?}"))),
        }
    }

    /// `bool(value)`: Python truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            RowValue::Null => false,
            RowValue::Bool(b) => *b,
            RowValue::Int(i) => *i != 0,
            RowValue::Float(f) => *f != 0.0,
            RowValue::Str(s) => !s.is_empty(),
            // `Decimal.__bool__`: a NaN or an infinity is true, a finite value when a digit isn't 0.
            RowValue::Decimal(d) => match parse_decimal(d) {
                Some(Decimal::Finite { digits, .. }) => digits.bytes().any(|b| b != b'0'),
                _ => true,
            },
            RowValue::DateTime(_) => true,
            RowValue::Bytes(b) => !b.is_empty(),
            RowValue::Array(a) => !a.is_empty(),
            RowValue::Map(m) => !m.is_empty(),
        }
    }

    /// `str(value)`, for the values a group column holds (text, numbers, booleans). Others are refused.
    pub fn py_str(&self) -> Result<String, ConversionError> {
        match self {
            RowValue::Str(s) => Ok(s.clone()),
            RowValue::Int(i) => Ok(i.to_string()),
            RowValue::Float(f) => Ok(pyfmt::float_repr(*f)),
            RowValue::Bool(true) => Ok("True".into()),
            RowValue::Bool(false) => Ok("False".into()),
            RowValue::Null => Ok("None".into()),
            RowValue::DateTime(t) => {
                // str(aware UTC datetime): "2026-10-28 10:05:00+00:00"
                Ok(t.isoformat().replacen('T', " ", 1))
            }
            other => Err(ConversionError(format!("str() of {other:?} isn't ported"))),
        }
    }
}

/// `float(Decimal(text))`: the nearest double (Python rounds a Decimal correctly, as Rust's parser does).
/// A `Decimal` as `str(Decimal)` writes it: `[-]digits[.digits][E[+-]digits]`, `[-]Infinity`,
/// `[-]NaN[payload]` or `[-]sNaN[payload]` (letters in any case).
enum Decimal {
    /// The value is `digits × 10^exponent`.
    Finite {
        negative: bool,
        digits: String,
        exponent: i64,
    },
    Infinite {
        negative: bool,
    },
    Nan {
        negative: bool,
        signalling: bool,
    },
}

fn parse_decimal(text: &str) -> Option<Decimal> {
    let t = text.trim();
    let (negative, body) = match t.as_bytes().first() {
        Some(b'-') => (true, t.get(1..)?),
        Some(b'+') => (false, t.get(1..)?),
        _ => (false, t),
    };
    let lower = body.to_ascii_lowercase();
    if lower == "inf" || lower == "infinity" {
        return Some(Decimal::Infinite { negative });
    }
    for (prefix, signalling) in [("snan", true), ("nan", false)] {
        if let Some(payload) = lower.strip_prefix(prefix) {
            return payload
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then_some(Decimal::Nan {
                    negative,
                    signalling,
                });
        }
    }
    let (mantissa, exponent) = match lower.split_once('e') {
        Some((m, e)) => (m, e.parse::<i64>().ok()?),
        None => (lower.as_str(), 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    if !whole
        .bytes()
        .chain(fraction.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let exponent = exponent.checked_sub(i64::try_from(fraction.len()).ok()?)?;
    Some(Decimal::Finite {
        negative,
        digits: format!("{whole}{fraction}"),
        exponent,
    })
}

/// 2^127, exactly a float.
const TWO_POW_127: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;

/// `int(f)` (the float truncated) when it fits 128 bits: from `-2^127` up to, not including,
/// `2^127`, every float's truncation is an `i128` exactly. `None` past that, and for NaN and the
/// infinities.
pub(crate) fn truncated_i128(f: f64) -> Option<i128> {
    let t = f.trunc();
    (-TWO_POW_127..TWO_POW_127)
        .contains(&t)
        .then_some(t as i128)
}

/// `float(Decimal)`: the nearest double; a quiet NaN reads as NaN, a signalling one raises.
fn decimal_to_f64(text: &str) -> Result<f64, ConversionError> {
    match parse_decimal(text) {
        Some(Decimal::Nan {
            signalling: true, ..
        }) => Err(ConversionError(
            "cannot convert signaling NaN to float".into(),
        )),
        Some(Decimal::Nan { negative, .. }) => Ok(if negative { -f64::NAN } else { f64::NAN }),
        Some(Decimal::Infinite { negative }) => Ok(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        }),
        // Rust's parse is correctly rounded, as Python's float() of the decimal text is.
        Some(Decimal::Finite { .. }) => text
            .trim()
            .parse::<f64>()
            .map_err(|_| ConversionError(format!("not a decimal: {text}"))),
        None => Err(ConversionError(format!("not a decimal: {text}"))),
    }
}

/// `int(Decimal)`: the value truncated toward zero, exactly. Past 128 bits (where Python's int
/// still holds it) the conversion is refused.
fn decimal_to_int(text: &str) -> Result<i128, ConversionError> {
    let (negative, digits, exponent) = match parse_decimal(text) {
        Some(Decimal::Finite {
            negative,
            digits,
            exponent,
        }) => (negative, digits, exponent),
        Some(Decimal::Nan { .. }) => {
            return Err(ConversionError("cannot convert NaN to integer".into()))
        }
        Some(Decimal::Infinite { .. }) => {
            return Err(ConversionError("cannot convert Infinity to integer".into()))
        }
        None => return Err(ConversionError(format!("not a decimal: {text}"))),
    };
    let too_big = || ConversionError(format!("int({text}) is past 128 bits"));
    let kept: &str = if exponent >= 0 {
        &digits
    } else {
        let drop = usize::try_from(exponent.unsigned_abs()).map_err(|_| too_big())?;
        digits
            .get(..digits.len().saturating_sub(drop))
            .unwrap_or("")
    };
    // A negative value accumulates below zero, so the least i128 (-2^127, whose magnitude no
    // i128 holds) reads too.
    let mut value: i128 = 0;
    for b in kept.bytes() {
        let digit = i128::from(b.wrapping_sub(b'0'));
        value = value
            .checked_mul(10)
            .and_then(|v| {
                if negative {
                    v.checked_sub(digit)
                } else {
                    v.checked_add(digit)
                }
            })
            .ok_or_else(too_big)?;
    }
    if exponent > 0 {
        for _ in 0..exponent {
            if value == 0 {
                break;
            }
            value = value.checked_mul(10).ok_or_else(too_big)?;
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_follow_python() {
        assert_eq!(RowValue::Str(" 12.5 ".into()).py_float(), Ok(12.5));
        assert_eq!(RowValue::Decimal("0.1".into()).py_float(), Ok(0.1));
        assert_eq!(RowValue::Int(3).py_str(), Ok("3".into()));
        assert_eq!(RowValue::Float(3.0).py_str(), Ok("3.0".into()));
        assert_eq!(RowValue::Float(2.9).py_int(), Ok(2));
        assert_eq!(RowValue::Str("1_000".into()).py_int(), Ok(1000));
        assert!(!RowValue::Str(String::new()).truthy());
        assert!(RowValue::Str("false".into()).truthy());
    }
}
