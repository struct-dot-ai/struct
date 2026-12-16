//! Python's text forms, where SQL text, parameters or messages depend on them.
//!
//! - [`float_repr`] is `repr(float)` (and `str(float)`): the shortest digits that read back, in
//!   Python's layout (`10.0`, `1e-05`, `1e+16`).
//! - [`format_g`] is `f"{x:g}"`.
//! - [`parse_float`] is `float(str)`, [`int_text`] is `int(str)` (exactly, at any size) and
//!   [`float_int_text`] is `int(float)`.
//! - [`str_repr`] is `repr(str)`.
//! - [`is_space`], [`strip`] and [`split_whitespace`] are `str.isspace`, `str.strip()` and `str.split()`.

/// `repr(x)` for a Python float.
pub fn float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let (negative, digits, exp) = shortest_digits(x);
    let decpt = exp.saturating_add(1);
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    // CPython's float_repr_style 'short', mode 'r': an exponent when decpt <= -4 or decpt > 16.
    if decpt <= -4 || decpt > 16 {
        let mut chars = digits.chars();
        if let Some(first) = chars.next() {
            out.push(first);
        }
        let rest: String = chars.collect();
        if !rest.is_empty() {
            out.push('.');
            out.push_str(&rest);
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exp.unsigned_abs()));
        return out;
    }
    let len = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..decpt.unsigned_abs() {
            out.push('0');
        }
        out.push_str(&digits);
    } else if decpt >= len {
        out.push_str(&digits);
        for _ in 0..(decpt - len) {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        let cut = usize::try_from(decpt).unwrap_or(0);
        out.push_str(digits.get(..cut).unwrap_or(""));
        out.push('.');
        out.push_str(digits.get(cut..).unwrap_or(""));
    }
    out
}

/// (negative, the shortest significant digits that read back as `x`, the decimal exponent of the
/// first digit), for a finite nonzero `x`.
pub(crate) fn shortest_digits(x: f64) -> (bool, String, i32) {
    // Rust's `{:e}` without a precision writes the shortest round-trip digits: `1.2345e-7`.
    let text = format!("{:e}", x.abs());
    let (mantissa, exp) = text.split_once('e').unwrap_or((text.as_str(), "0"));
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    (x < 0.0, digits.to_string(), exp.parse::<i32>().unwrap_or(0))
}

/// `f"{x:g}"`: six significant digits, an exponent below 1e-4 or from 1e6, no trailing zeros.
pub fn format_g(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0" } else { "0" }.to_string();
    }
    let text = format!("{:.5e}", x.abs());
    let (mantissa, exp) = text.split_once('e').unwrap_or((text.as_str(), "0"));
    let exp = exp.parse::<i32>().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let mut out = String::new();
    if x < 0.0 {
        out.push('-');
    }
    if !(-4..6).contains(&exp) {
        let digits = digits.trim_end_matches('0');
        let mut chars = digits.chars();
        if let Some(first) = chars.next() {
            out.push(first);
        }
        let rest: String = chars.collect();
        if !rest.is_empty() {
            out.push('.');
            out.push_str(&rest);
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exp.unsigned_abs()));
        return out;
    }
    // Fixed: the six digits with the point after digit exp + 1, trailing zeros removed.
    let point = exp + 1;
    let fixed = if point <= 0 {
        let mut s = String::from("0.");
        for _ in 0..point.unsigned_abs() {
            s.push('0');
        }
        s.push_str(&digits);
        s
    } else {
        let cut = usize::try_from(point).unwrap_or(0).min(digits.len());
        let mut s = digits.get(..cut).unwrap_or("").to_string();
        let rest = digits.get(cut..).unwrap_or("");
        if !rest.is_empty() {
            s.push('.');
            s.push_str(rest);
        }
        s
    };
    let fixed = if fixed.contains('.') {
        fixed
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    } else {
        fixed
    };
    out.push_str(&fixed);
    out
}

/// `x // y` for Python floats (CPython's `float_floor_div`: `fmod`, then a correction), for finite
/// `x` and nonzero `y`.
pub fn float_floordiv(x: f64, y: f64) -> f64 {
    let mut m = x % y;
    let mut div = (x - m) / y;
    if m != 0.0 && ((y < 0.0) != (m < 0.0)) {
        m += y;
        div -= 1.0;
    }
    let _ = m;
    if div == 0.0 {
        return 0.0f64.copysign(x / y);
    }
    let mut floordiv = div.floor();
    if div - floordiv > 0.5 {
        floordiv += 1.0;
    }
    floordiv
}

/// `round(x, ndigits)` for a Python float and `ndigits` from 0 to 22 (None past 22, which no caller
/// needs). CPython rounds the exact binary value to `ndigits` decimal places, half to even
/// (`_Py_dg_dtoa` mode 3), and reads that decimal back correctly rounded (`_Py_dg_strtod`); NaN and
/// the infinities round to themselves, and the sign of a zero is kept.
pub fn py_round(x: f64, ndigits: u32) -> Option<f64> {
    let scale = 10u128.checked_pow(ndigits).filter(|_| ndigits <= 22)?;
    if !x.is_finite() {
        return Some(x);
    }
    let bits = x.to_bits();
    let biased = i32::try_from((bits >> 52) & 0x7ff).unwrap_or(0);
    let fraction = bits & ((1u64 << 52) - 1);
    // |x| = mantissa * 2^exponent exactly.
    let (mantissa, exponent) = if biased == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1u64 << 52), biased - 1075)
    };
    if mantissa == 0 || exponent >= 0 {
        return Some(x); // a zero, or a whole number: its decimal places are already zeros
    }
    let shift = exponent.unsigned_abs();
    // mantissa < 2^53 and scale <= 10^22 < 2^74, so their product fits 128 bits.
    let scaled = u128::from(mantissa) * scale;
    let quotient = if shift >= 128 {
        0 // the scaled value is below 2^127 <= half a unit: it rounds to 0
    } else {
        let quotient = scaled >> shift;
        let remainder = scaled - (quotient << shift);
        let half = 1u128 << (shift - 1);
        if remainder > half || (remainder == half && quotient & 1 == 1) {
            quotient + 1
        } else {
            quotient
        }
    };
    let magnitude: f64 = format!("{quotient}e-{ndigits}").parse().ok()?;
    Some(if x < 0.0 { -magnitude } else { magnitude })
}

/// Python 3.12's builtin `sum()` of floats: the start `0` plus the first item, then Neumaier's
/// compensated sum of the rest, the compensation added at the end when it is finite and nonzero.
/// An empty iterable sums to `0.0` (Python's int `0`, which every use here reads as a float).
pub fn py_sum(xs: impl IntoIterator<Item = f64>) -> f64 {
    let mut it = xs.into_iter();
    let Some(first) = it.next() else {
        return 0.0;
    };
    let mut total = 0.0 + first;
    let mut c = 0.0f64;
    for x in it {
        let t = total + x;
        if total.abs() >= x.abs() {
            c += (total - t) + x;
        } else {
            c += (x - t) + total;
        }
        total = t;
    }
    if c != 0.0 && c.is_finite() {
        total += c;
    }
    total
}

/// Python's `min()` and `max()` of floats: the first item, replaced by each later one that compares
/// less (more); `None` when empty.
pub fn py_min(xs: &[f64]) -> Option<f64> {
    let (first, rest) = xs.split_first()?;
    Some(rest.iter().fold(*first, |m, x| if *x < m { *x } else { m }))
}

/// See [`py_min`].
pub fn py_max(xs: &[f64]) -> Option<f64> {
    let (first, rest) = xs.split_first()?;
    Some(rest.iter().fold(*first, |m, x| if *x > m { *x } else { m }))
}

/// The C library's `pow`, which Python's `float ** float` and `math.pow` call for a finite positive
/// base (and the magnitude of a negative one). `black_box` keeps the compiler from rewriting it:
/// LLVM turns `pow(x, 2.0)` into `x * x` and `pow(2.0, y)` into `exp2(y)`, and glibc's `pow`
/// differs from both in the last bit for some inputs.
pub fn libm_pow(x: f64, y: f64) -> f64 {
    std::hint::black_box(x).powf(std::hint::black_box(y))
}

/// `v ** 2` for a Python float `v` (CPython's `float_pow`): zero, NaN and infinity are answered
/// before the C library is asked, a negative base squares its magnitude.
pub fn py_square(v: f64) -> f64 {
    if v == 0.0 {
        return 0.0;
    }
    if v.is_nan() || v.is_infinite() {
        return v * v;
    }
    let magnitude = v.abs();
    if magnitude == 1.0 {
        return 1.0;
    }
    libm_pow(magnitude, 2.0)
}

/// `_PyUnicode_TransformDecimalAndSpaceToASCII`, which `float()` and `int()` apply to text first:
/// Unicode whitespace reads as a space and a decimal digit (category Nd) as its ASCII digit; any other
/// character past ASCII ends the text there as `?`, which no number parses (None).
pub fn decimal_and_space_to_ascii(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if u32::from(c) < 127 {
            out.push(c);
        } else if is_space(c) {
            out.push(' ');
        } else {
            let digit = crate::pyunicode::decimal(c)?;
            out.push(char::from_digit(digit, 10)?);
        }
    }
    Some(out)
}

/// `str.isspace()` for one character.
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{0b}'
            | '\u{0c}'
            | '\r'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{1f}'
            | ' '
            | '\u{85}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// `str.strip()`.
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `str.split()`: the runs between whitespace.
pub fn split_whitespace(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_space).filter(|part| !part.is_empty())
}

/// `Py_ISSPACE`: the whitespace `int()` and `float()` skip around a number once
/// [`decimal_and_space_to_ascii`] has made the text ASCII. Not `\x1c`-`\x1f`, though `str.isspace`
/// says they are: Python's `int("\x1c5")` raises.
fn is_number_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r')
}

/// `sys.int_info.default_max_str_digits`: `int()` refuses a longer run of digits.
pub const MAX_INT_DIGITS: usize = 4300;

/// `int(text)` for a Python `str`, base 10: the integer as decimal text (`-12`, `0`; no `+`, no
/// leading zeros), exactly and at any size. Python reads any script's decimal digits, whitespace
/// around the number, a sign, and an underscore only between two digits (not `0_`, `_0`, `+_0` or
/// `1__0`). Err: the `ValueError`'s text, `invalid literal for int() with base 10: '…'` (its repr
/// cut at 200 characters, as CPython's `%.200R` cuts it), or the digit limit's.
pub fn int_text(text: &str) -> Result<String, String> {
    let invalid = || {
        let repr: String = str_repr(text).chars().take(200).collect();
        format!("invalid literal for int() with base 10: {repr}")
    };
    let ascii = decimal_and_space_to_ascii(text).ok_or_else(invalid)?;
    let s = ascii.trim_matches(is_number_space);
    let (negative, body) = match s.as_bytes().first() {
        Some(b'-') => (true, s.get(1..).unwrap_or("")),
        Some(b'+') => (false, s.get(1..).unwrap_or("")),
        _ => (false, s),
    };
    let bytes = body.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_digit)
        || !bytes.last().is_some_and(u8::is_ascii_digit)
    {
        return Err(invalid());
    }
    let mut digits = String::with_capacity(bytes.len());
    let mut after_underscore = false;
    for &b in bytes {
        match b {
            b'0'..=b'9' => {
                digits.push(char::from(b));
                after_underscore = false;
            }
            b'_' if !after_underscore => after_underscore = true,
            _ => return Err(invalid()),
        }
    }
    if digits.len() > MAX_INT_DIGITS {
        return Err(format!(
            "Exceeds the limit ({MAX_INT_DIGITS} digits) for integer string conversion: value has {} \
             digits; use sys.set_int_max_str_digits() to increase the limit",
            digits.len()
        ));
    }
    let magnitude = digits.trim_start_matches('0');
    Ok(match (magnitude.is_empty(), negative) {
        (true, _) => "0".to_string(),
        (false, true) => format!("-{magnitude}"),
        (false, false) => magnitude.to_string(),
    })
}

/// `int(x)` for a finite float: its integer part, exactly (`-1e300` has 301 digits); `-0.0` is `0`.
pub fn float_int_text(x: f64) -> String {
    let whole = x.trunc();
    if whole == 0.0 {
        return "0".to_string();
    }
    format!("{whole:.0}")
}

/// `float(text)` for a Python `str`, or None where it raises `ValueError`.
///
/// Any script's decimal digits, whitespace around the number (as [`int_text`] skips it), a sign,
/// `inf`, `infinity` and `nan` in any case, and single underscores between digits are accepted.
pub fn parse_float(text: &str) -> Option<f64> {
    let ascii = decimal_and_space_to_ascii(text)?;
    let s = ascii.trim_matches(is_number_space);
    let (sign, body) = match s.as_bytes().first() {
        Some(b'+') => (1.0, s.get(1..)?),
        Some(b'-') => (-1.0, s.get(1..)?),
        _ => (1.0, s),
    };
    let lower = body.to_ascii_lowercase();
    if lower == "inf" || lower == "infinity" {
        return Some(sign * f64::INFINITY);
    }
    if lower == "nan" {
        return Some(f64::NAN);
    }
    let cleaned = digits_without_underscores(body)?;
    let value: f64 = cleaned.parse().ok()?;
    Some(sign * value)
}

/// `body` (unsigned) checked against Python's float grammar, with its underscores removed.
fn digits_without_underscores(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    let mut mantissa_digits = 0;
    // digits [ '.' digits ] [ e [sign] digits ], each digit run allowing single '_' between digits
    let run = |i: &mut usize, out: &mut String| -> Option<usize> {
        let mut count = 0;
        while let Some(&b) = bytes.get(*i) {
            if b.is_ascii_digit() {
                out.push(char::from(b));
                count += 1;
                *i += 1;
            } else if b == b'_' {
                let before = *i > 0 && bytes.get(*i - 1).is_some_and(u8::is_ascii_digit);
                let after = bytes.get(*i + 1).is_some_and(u8::is_ascii_digit);
                if !(before && after) {
                    return None;
                }
                *i += 1;
            } else {
                break;
            }
        }
        Some(count)
    };
    mantissa_digits += run(&mut i, &mut out)?;
    if bytes.get(i) == Some(&b'.') {
        out.push('.');
        i += 1;
        if bytes.get(i) == Some(&b'_') {
            return None;
        }
        mantissa_digits += run(&mut i, &mut out)?;
    }
    if mantissa_digits == 0 {
        return None;
    }
    if matches!(bytes.get(i), Some(b'e') | Some(b'E')) {
        out.push('e');
        i += 1;
        if let Some(&b) = bytes.get(i) {
            if b == b'+' || b == b'-' {
                out.push(char::from(b));
                i += 1;
            }
        }
        if bytes.get(i) == Some(&b'_') {
            return None;
        }
        if run(&mut i, &mut out)? == 0 {
            return None;
        }
    }
    if i != bytes.len() {
        return None;
    }
    Some(out)
}

/// `repr(s)` for a Python `str`.
///
/// Printable characters are kept; others are escaped as Python escapes them. "Printable" follows
/// Unicode's categories for the control, format, separator and private-use characters the
/// private `is_printable` lists; an unassigned code point (which Python escapes) is kept.
pub fn str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_printable(c) => out.push(c),
            c => {
                let code = u32::from(c);
                if code < 0x100 {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code < 0x10000 {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// `str.isprintable()` for one character, over the Unicode database Python 3.12 ships.
fn is_printable(c: char) -> bool {
    crate::pyunicode::is_printable(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_repr_matches_python() {
        let cases: &[(f64, &str)] = &[
            (10.0, "10.0"),
            (0.1, "0.1"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (123456789012345678.0, "1.2345678901234568e+17"),
            (-2.5, "-2.5"),
            (0.999, "0.999"),
            (900.0, "900.0"),
            (1.5e-7, "1.5e-07"),
            (1e100, "1e+100"),
            (5e-324, "5e-324"),
            (0.95, "0.95"),
            (2592000.0, "2592000.0"),
        ];
        for (x, want) in cases {
            assert_eq!(float_repr(*x), *want, "{x}");
        }
    }

    #[test]
    fn format_g_matches_python() {
        let cases: &[(f64, &str)] = &[
            (60.0, "60"),
            (60.5, "60.5"),
            (1234567.0, "1.23457e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (100000.0, "100000"),
            (0.5, "0.5"),
        ];
        for (x, want) in cases {
            assert_eq!(format_g(*x), *want, "{x}");
        }
    }

    #[test]
    fn parse_float_follows_python() {
        assert_eq!(parse_float(" 1e3 "), Some(1000.0));
        assert_eq!(parse_float("1_000.5"), Some(1000.5));
        assert_eq!(parse_float("1__0"), None);
        assert_eq!(parse_float("_1"), None);
        assert_eq!(parse_float("1_"), None);
        assert_eq!(parse_float(".5"), Some(0.5));
        assert_eq!(parse_float("5."), Some(5.0));
        assert_eq!(parse_float("-Infinity"), Some(f64::NEG_INFINITY));
        assert!(parse_float("nan").is_some_and(f64::is_nan));
        assert_eq!(parse_float("abc"), None);
        assert_eq!(parse_float("."), None);
        assert_eq!(parse_float("1e"), None);
        assert_eq!(parse_float("True"), None);
    }

    #[test]
    fn str_repr_matches_python() {
        assert_eq!(str_repr("abc"), "'abc'");
        assert_eq!(str_repr("it's"), "\"it's\"");
        assert_eq!(str_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(str_repr("a\nb\\"), "'a\\nb\\\\'");
        assert_eq!(str_repr("\u{7f}é"), "'\\x7fé'");
    }
}
