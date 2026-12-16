//! Python's own behaviour, where the areas' text depends on it: number text and rounding, the string
//! methods and character classes whose Unicode rules differ from Rust's, `json.dumps`, hashlib's
//! SHA-256, and the text of a `datetime`.
//!
//! Each function does what the Python expression in its docs does, byte for byte, as CPython 3.12
//! does it, and returns `None` where Python raises. It also returns `None` past 2^20 places or
//! spaces of padding, which Python writes out and no card asks for. A float is rounded from its
//! exact binary value, half to even, as CPython's `round()` and `format()` round it. A string is
//! measured, cut and padded in Unicode code points.
//!
//! What Rust already does as Python does is not repeated here: `abs`, `+ - * /`, comparisons,
//! `f64::sqrt`, `ln` and `log10` for a positive finite float, `str::replace`, `starts_with`,
//! `split(sep)`, `split_once` (`partition`), `trim_*_matches(chars)` (`strip(chars)`), `join`, and
//! `to_string` of an integer (`str(int)`).

use std::cmp::Ordering;

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Timelike, Utc};
use sha2::{Digest, Sha256};
use struct_ql::json::Json;
use struct_ql::pyfmt;

// Numbers.

/// The largest precision or number of places Python's `format` takes: CPython 3.12 refuses one past
/// `INT_MAX` less 1024 (`ValueError: precision too big`), for `nan` and `inf` too.
const LARGEST_PRECISION: usize = 2_147_482_623;

/// Places that hold every digit of any float: the smallest has 1074 after the point, and none has
/// more than 767 significant digits, so rounding to this many significant digits changes nothing.
const EXACT_PLACES: usize = 1100;

/// The most places [`fixed`] writes and the most spaces [`ljust`] and [`rjust`] add, far past any
/// card's text. Python writes more, megabytes to gigabytes of zeros or spaces; past this these
/// functions answer `None` rather than build such a text.
const LONGEST_PADDING: usize = 1 << 20;

/// `round(x, ndigits)`: `x`'s exact value rounded half to even to `ndigits` decimal places (to tens,
/// hundreds and so on when negative), read back as the nearest float. NaN and the infinities round
/// to themselves; past 323 places Python returns `x`, and before -308 a zero of `x`'s sign. `None`
/// where the result overflows, as Python raises `OverflowError`.
pub fn round(x: f64, ndigits: i32) -> Option<f64> {
    if !x.is_finite() || ndigits > 323 {
        return Some(x);
    }
    if ndigits < -308 {
        return Some(0.0 * x);
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    let digits = rounded_digits(x, ndigits);
    // Cannot overflow: `ndigits` is within -308..=323 here.
    #[allow(clippy::arithmetic_side_effects)]
    let rounded: f64 = format!("{sign}{digits}e{}", -ndigits).parse().ok()?;
    rounded.is_finite().then_some(rounded)
}

/// `round(x)`, with no `ndigits`: the whole number nearest `x`, half to even. Python returns an
/// `int`; this returns it as a float, which holds every whole number a float rounds to exactly.
/// `None` for NaN (`ValueError`) and the infinities (`OverflowError`).
pub fn round_whole(x: f64) -> Option<f64> {
    x.is_finite().then(|| x.round_ties_even() + 0.0)
}

/// `int(x)` for a float: its whole part, cut toward zero, as a float (see [`round_whole`]). `None`
/// for NaN (`ValueError`) and the infinities (`OverflowError`).
pub fn trunc(x: f64) -> Option<f64> {
    x.is_finite().then(|| x.trunc() + 0.0)
}

/// `math.floor(x)`: the largest whole number not above `x`, as a float. `None` for NaN and the
/// infinities, which Python refuses.
pub fn floor(x: f64) -> Option<f64> {
    x.is_finite().then(|| x.floor() + 0.0)
}

/// `math.ceil(x)`: the smallest whole number not below `x`, as a float. `None` for NaN and the
/// infinities, which Python refuses.
pub fn ceil(x: f64) -> Option<f64> {
    x.is_finite().then(|| x.ceil() + 0.0)
}

/// `str(int(x))` for a float: every digit of its whole part (`1e23` has 24). `None` for NaN and the
/// infinities.
pub fn int_text(x: f64) -> Option<String> {
    x.is_finite().then(|| pyfmt::float_int_text(x))
}

/// `format(int(x), ",")` for a float: every digit of its whole part, in groups of three. `None` for
/// NaN and the infinities, which Python's `int()` refuses.
pub fn int_grouped(x: f64) -> Option<String> {
    if !x.is_finite() {
        return None;
    }
    let whole = x.trunc();
    if whole == 0.0 {
        return Some("0".to_string());
    }
    let digits = format!("{:.0}", whole.abs());
    let sign = if whole < 0.0 { "-" } else { "" };
    Some(format!("{sign}{}", group_digits(&digits)))
}

/// `format(n, ",")` for an `int`: its digits in groups of three.
pub fn grouped(n: i128) -> String {
    let digits = n.unsigned_abs().to_string();
    let sign = if n < 0 { "-" } else { "" };
    format!("{sign}{}", group_digits(&digits))
}

/// `format(x, f".{places}f")`: rounded half to even, with a minus sign whenever the float is
/// negative, even when it rounds to zero; `nan`, `inf` and `-inf` as Python writes them. `None`
/// past 2,147,482,623 places, where Python raises `ValueError`, and for a finite `x` past 2^20
/// places, where Python writes megabytes of zeros that no card asks for.
pub fn fixed(x: f64, places: usize) -> Option<String> {
    fixed_with(x, places, false)
}

/// `format(x, f",.{places}f")`: [`fixed`] with the whole part in groups of three.
pub fn fixed_grouped(x: f64, places: usize) -> Option<String> {
    fixed_with(x, places, true)
}

/// `format(x, f".{precision}g")`, and `format(x, "g")` with a precision of 6: `precision`
/// significant digits (0 reads as 1), rounded half to even; an exponent when the rounded value is
/// below 1e-4 or has more whole digits than `precision`; trailing zeros dropped, and the point with
/// them. `-0`, `nan`, `inf` and `-inf` as Python writes them. `None` past a precision of
/// 2,147,482,623, where Python raises `ValueError`.
// Cannot overflow: a float's decimal exponent is within -324..=308 and its digits at most
// `EXACT_PLACES` (see below).
#[allow(clippy::arithmetic_side_effects)]
pub fn general(x: f64, precision: usize) -> Option<String> {
    if precision > LARGEST_PRECISION {
        return None;
    }
    if x.is_nan() {
        return Some("nan".to_string());
    }
    if x.is_infinite() {
        return Some(if x > 0.0 { "inf" } else { "-inf" }.to_string());
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return Some(format!("{sign}0"));
    }
    let precision = precision.max(1);
    // Past the float's own digits more precision only adds zeros, which `g` drops: the digits are
    // worked out to at most `EXACT_PLACES`, and the precision asked for only picks the notation.
    let (digits, exponent) = significant(x, precision.min(EXACT_PLACES))?;
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    if exponent < -4 || usize::try_from(exponent).is_ok_and(|exponent| exponent >= precision) {
        let (first, rest) = digits.split_at_checked(1).unwrap_or((digits, ""));
        let point = if rest.is_empty() { "" } else { "." };
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        return Some(format!(
            "{sign}{first}{point}{rest}e{exponent_sign}{:02}",
            exponent.unsigned_abs()
        ));
    }
    // A float's exponent is within -324 to 308, and here at least -4, and its digits are at most
    // `EXACT_PLACES`: none of this arithmetic can overflow.
    let length = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    if exponent < 0 {
        let zeros = "0".repeat(usize::try_from(-exponent - 1).unwrap_or(0));
        return Some(format!("{sign}0.{zeros}{digits}"));
    }
    if length <= exponent + 1 {
        let zeros = "0".repeat(usize::try_from(exponent + 1 - length).unwrap_or(0));
        return Some(format!("{sign}{digits}{zeros}"));
    }
    let cut = usize::try_from(exponent + 1).unwrap_or(0);
    let (whole, fraction) = digits.split_at_checked(cut).unwrap_or((digits, ""));
    Some(format!("{sign}{whole}.{fraction}"))
}

/// `str(x)` and `repr(x)` for a float: the shortest digits that read back as `x`, in Python's layout:
/// a point and a zero on a whole number (`10.0`), an exponent from 1e16 up and below 1e-4 (`1e+16`,
/// `1e-05`), and `nan`, `inf`, `-inf`, `-0.0`.
// Cannot overflow: the exponent is within -4..=15 where it is used, and the digits at most 17.
#[allow(clippy::arithmetic_side_effects)]
pub fn float_text(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{sign}0.0");
    }
    let (digits, exponent) = shortest(x);
    if !(-4..16).contains(&exponent) {
        let (first, rest) = digits.split_at_checked(1).unwrap_or((&digits, ""));
        let point = if rest.is_empty() { "" } else { "." };
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        return format!(
            "{sign}{first}{point}{rest}e{exponent_sign}{:02}",
            exponent.unsigned_abs()
        );
    }
    let length = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    if exponent < 0 {
        let zeros = "0".repeat(usize::try_from(-exponent - 1).unwrap_or(0));
        return format!("{sign}0.{zeros}{digits}");
    }
    if length <= exponent + 1 {
        let zeros = "0".repeat(usize::try_from(exponent + 1 - length).unwrap_or(0));
        return format!("{sign}{digits}{zeros}.0");
    }
    let cut = usize::try_from(exponent + 1).unwrap_or(0);
    let (whole, fraction) = digits.split_at_checked(cut).unwrap_or((&digits, ""));
    format!("{sign}{whole}.{fraction}")
}

/// The shortest digits that read back as `|x|` (finite, nonzero), and the decimal exponent of the
/// first. Of two as short, the nearer to `x`, and on a tie the even one, as CPython's `repr` picks:
/// Rust's own shortest text takes the upper one on a tie, so `1113281097790509.25` is
/// `1113281097790509.2` in Python and `1113281097790509.3` in Rust.
fn shortest(x: f64) -> (String, i32) {
    let rust = format!("{:e}", x.abs());
    let (mantissa, exponent) = rust.split_once('e').unwrap_or((&rust, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let length = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    // The nearest decimal of that many digits is Python's answer whenever it reads back; it fails
    // only beside a power of two, where the floats below are closer together than those above and
    // the one decimal that reads back is Rust's.
    // Cannot overflow: a float's decimal exponent is within -324..=309, its shortest digits at
    // most 17.
    #[allow(clippy::arithmetic_side_effects)]
    let nearest = significant(x, digits.len()).filter(|(nearest, nearest_exponent)| {
        format!("{nearest}e{}", nearest_exponent - length + 1)
            .parse::<f64>()
            .is_ok_and(|value| value == x.abs())
    });
    let (digits, exponent) = nearest.unwrap_or((digits, exponent));
    match digits.trim_end_matches('0') {
        "" => ("0".to_string(), exponent),
        trimmed => (trimmed.to_string(), exponent),
    }
}

/// `divmod(a, b)` for floats, CPython's way: the remainder from `fmod`, given the sign of `b`, and
/// the quotient snapped to a whole number. `None` when `b` is zero (`ZeroDivisionError`).
pub fn divmod(a: f64, b: f64) -> Option<(f64, f64)> {
    if b == 0.0 {
        return None;
    }
    let mut remainder = a % b;
    let mut quotient = (a - remainder) / b;
    if remainder != 0.0 {
        if (b < 0.0) != (remainder < 0.0) {
            remainder += b;
            quotient -= 1.0;
        }
    } else {
        remainder = 0.0f64.copysign(b);
    }
    let whole = if quotient != 0.0 {
        let floored = quotient.floor();
        if quotient - floored > 0.5 {
            floored + 1.0
        } else {
            floored
        }
    } else {
        0.0f64.copysign(a / b)
    };
    Some((whole, remainder))
}

/// `divmod(a, b)` for integers: the quotient rounded down, and the remainder with the sign of `b`.
/// `None` when `b` is zero (`ZeroDivisionError`), or for `i64::MIN // -1`, which needs a wider
/// integer than this returns.
// Cannot overflow: a remainder that is not 0 means |b| ≥ 2, so |quotient| ≤ 2^62, and with signs
// that differ, `remainder + b` lies between the two.
#[allow(clippy::arithmetic_side_effects)]
pub fn divmod_int(a: i64, b: i64) -> Option<(i64, i64)> {
    let quotient = a.checked_div(b)?;
    let remainder = a.checked_rem(b)?;
    if remainder != 0 && ((remainder < 0) != (b < 0)) {
        Some((quotient - 1, remainder + b))
    } else {
        Some((quotient, remainder))
    }
}

/// `sum(xs)` for floats, as Python 3.12 adds them: Neumaier's compensated sum, so `sum([0.1] * 10)`
/// is `1.0`. Rust's `iter().sum()` adds them plainly and can differ in the last digit.
pub fn sum(xs: &[f64]) -> f64 {
    pyfmt::py_sum(xs.iter().copied())
}

/// `min(xs)` for floats: the first item, replaced by each later one that compares less. A NaN first
/// stays (`min([nan, 1.0])` is NaN, where Rust's `f64::min` answers 1.0). `None` when empty
/// (`ValueError`).
pub fn min(xs: &[f64]) -> Option<f64> {
    pyfmt::py_min(xs)
}

/// `max(xs)` for floats; see [`min`].
pub fn max(xs: &[f64]) -> Option<f64> {
    pyfmt::py_max(xs)
}

/// `float(text)`: Python's float syntax, with any script's digits, whitespace around the number and
/// single underscores between digits. `None` where Python raises `ValueError`.
pub fn parse_float(text: &str) -> Option<f64> {
    pyfmt::parse_float(text)
}

/// `int(text)`: Python's integer syntax in base 10, with any script's digits, whitespace around the
/// number and single underscores between digits. `None` where Python raises `ValueError`, and for a
/// number outside `i64`, which Python would hold.
pub fn parse_int(text: &str) -> Option<i64> {
    pyfmt::int_text(text).ok()?.parse().ok()
}

/// `str(int(text))`: the integer [`parse_int`] reads, at any size, as its decimal digits: a `-`
/// for a negative one, no `+` and no leading zeros (`" +0_07 "` is `"7"`). `None` where Python
/// raises `ValueError`, past 4,300 digits too.
pub fn parse_int_text(text: &str) -> Option<String> {
    pyfmt::int_text(text).ok()
}

fn fixed_with(x: f64, places: usize, grouped: bool) -> Option<String> {
    if places > LARGEST_PRECISION {
        return None;
    }
    if x.is_nan() {
        return Some("nan".to_string());
    }
    if x.is_infinite() {
        return Some(if x > 0.0 { "inf" } else { "-inf" }.to_string());
    }
    if places > LONGEST_PADDING {
        return None;
    }
    let digits = rounded_digits(x, i32::try_from(places).ok()?);
    // Zeros in front up to one whole digit and `places` more. Not `format!`'s padding: it refuses a
    // width past 65,535 and panics.
    // Cannot overflow: `places` is at most `LONGEST_PADDING` here.
    #[allow(clippy::arithmetic_side_effects)]
    let zeros = (places + 1).saturating_sub(digits.len());
    let padded = format!("{}{digits}", "0".repeat(zeros));
    let cut = padded.len().saturating_sub(places);
    let (whole, fraction) = padded.split_at_checked(cut).unwrap_or((&padded, ""));
    let whole = if grouped {
        group_digits(whole)
    } else {
        whole.to_string()
    };
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if places == 0 {
        Some(format!("{sign}{whole}"))
    } else {
        Some(format!("{sign}{whole}.{fraction}"))
    }
}

/// `|x|` (finite, nonzero) rounded half to even to `precision` significant digits: the digits, exactly
/// `precision` of them, and the decimal exponent of the first. `None` past [`EXACT_PLACES`] digits,
/// which no float has, so the work stays small.
fn significant(x: f64, precision: usize) -> Option<(String, i32)> {
    if precision > EXACT_PLACES {
        return None;
    }
    let exact = format!("{:.*}", EXACT_PLACES, x.abs());
    let (whole, fraction) = exact.split_once('.').unwrap_or((&exact, ""));
    let exponent = if whole != "0" {
        i32::try_from(whole.len()).ok()?.checked_sub(1)?
    } else {
        let zeros = fraction.bytes().take_while(|digit| *digit == b'0').count();
        i32::try_from(zeros).ok()?.checked_add(1)?.checked_neg()?
    };
    let places = i32::try_from(precision)
        .ok()?
        .checked_sub(1)?
        .checked_sub(exponent)?;
    let digits = rounded_digits(x, places);
    if digits.len() > precision {
        // Rounding carried into a new digit (9.995 to three digits is 10.0): one more whole digit.
        Some((
            digits.chars().take(precision).collect(),
            exponent.checked_add(1)?,
        ))
    } else {
        Some((digits, exponent))
    }
}

/// The exact value of `|x|` (finite) rounded half to even to `places` decimal places, as the digits
/// of a whole number `d` with `|x|` close to `d × 10^-places`: no leading zeros, `0` for zero. The
/// work is as long as `places`, so callers keep it small.
// Cannot overflow: a float's whole part has at most 309 digits and `places` is an i32; `kept` holds
// ASCII digits, and only one below `9` is raised.
#[allow(clippy::arithmetic_side_effects)]
fn rounded_digits(x: f64, places: i32) -> String {
    // `EXACT_PLACES` hold every digit of any float, so this text is its exact value.
    let exact = format!("{:.*}", EXACT_PLACES, x.abs());
    let (whole, fraction) = exact.split_once('.').unwrap_or((&exact, ""));
    let keep = i64::try_from(whole.len()).unwrap_or(i64::MAX) + i64::from(places);
    let Ok(keep) = usize::try_from(keep) else {
        // The value is below a tenth of the place it is rounded to.
        return "0".to_string();
    };
    let digits: Vec<u8> = whole.bytes().chain(fraction.bytes()).collect();
    let mut kept: Vec<u8> = digits
        .iter()
        .copied()
        .chain(std::iter::repeat(b'0'))
        .take(keep)
        .collect();
    let mut dropped = digits.iter().copied().skip(keep);
    let round_up = match dropped.next() {
        Some(b'6'..=b'9') => true,
        Some(b'5') => {
            dropped.any(|digit| digit != b'0')
                || kept.last().is_some_and(|digit| (digit - b'0') % 2 == 1)
        }
        _ => false,
    };
    if round_up {
        let mut carry = true;
        for digit in kept.iter_mut().rev() {
            if *digit == b'9' {
                *digit = b'0';
            } else {
                *digit += 1;
                carry = false;
                break;
            }
        }
        if carry {
            kept.insert(0, b'1');
        }
    }
    let text: String = kept.into_iter().map(char::from).collect();
    match text.trim_start_matches('0') {
        "" => "0".to_string(),
        digits => digits.to_string(),
    }
}

/// Decimal digits in groups of three: `1,234,567`.
// Cannot overflow: a text's length is at most isize::MAX, so `count + count / 3` fits, and `index`
// is below `count`.
#[allow(clippy::arithmetic_side_effects)]
fn group_digits(digits: &str) -> String {
    let count = digits.chars().count();
    let mut out = String::with_capacity(count + count / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (count - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

// Strings. Python counts, cuts and pads in code points; Rust's `str::len` counts bytes.

/// `len(s)`: the number of code points (`"é"` is 1, `"e\u{301}"` is 2).
pub fn len(s: &str) -> usize {
    s.chars().count()
}

/// `s[start:stop]`, in code points: a negative index counts from the end, and both are clamped to
/// the text, so a slice past either end is shorter or empty, never an error. `None` is an index
/// left out.
pub fn slice(s: &str, start: Option<i64>, stop: Option<i64>) -> String {
    let count = i64::try_from(len(s)).unwrap_or(i64::MAX);
    let place = |index: Option<i64>, missing: i64| match index {
        None => missing,
        Some(index) if index < 0 => count.saturating_add(index).max(0),
        Some(index) => index.min(count),
    };
    let from = place(start, 0);
    let to = place(stop, count);
    if from >= to {
        return String::new();
    }
    let from = usize::try_from(from).unwrap_or(usize::MAX);
    let taken = usize::try_from(to).unwrap_or(0).saturating_sub(from);
    s.chars().skip(from).take(taken).collect()
}

/// `s.find(sub)`: the code-point index of the first `sub` in `s`, `None` where Python answers -1.
pub fn find(s: &str, sub: &str) -> Option<usize> {
    let byte = s.find(sub)?;
    s.get(..byte).map(len)
}

/// `s.lower()`: Unicode's full lower-case mapping (`"İ"` becomes `"i̇"`), with a capital sigma that
/// ends a word written final (`"ΟΔΟΣ"` becomes `"οδος"`). A character Python 3.12's Unicode 15.0
/// gives no case ([`NEWER_CASE`]) stays as it is.
pub fn lower(s: &str) -> String {
    keep_newer_case(s, s.to_lowercase(), |c| c.to_lowercase().count())
}

/// `s.upper()`: Unicode's full upper-case mapping (`"ß"` becomes `"SS"`), [`NEWER_CASE`] kept.
pub fn upper(s: &str) -> String {
    keep_newer_case(s, s.to_uppercase(), |c| c.to_uppercase().count())
}

/// `s.capitalize()`: the first character in title case (`"ǆ"` becomes `"ǅ"`, `"ß"` `"Ss"`, `"ﬁ"`
/// `"Fi"`), and the rest lower case as [`lower`] writes it, a final sigma judged with the first
/// character in place.
pub fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    // Lower-casing maps each character alone, except a capital sigma, which looks at its
    // neighbours; so the whole text is lowered and the first character's lower form replaced.
    let lowered = lower(s);
    let first_lowered: usize = lower(first.encode_utf8(&mut [0; 4])).len();
    let rest = lowered.get(first_lowered..).unwrap_or("");
    format!("{}{rest}", title_case(first))
}

/// Rust's case mapping of `s` (`mapped`, in which each character of `s` became `width(c)`
/// characters), with each character of [`NEWER_CASE`] put back as it was.
fn keep_newer_case(s: &str, mapped: String, width: impl Fn(char) -> usize) -> String {
    if !s.chars().any(is_newer_case) {
        return mapped;
    }
    let mut out = String::with_capacity(mapped.len());
    let mut pieces = mapped.chars();
    for c in s.chars() {
        let piece: String = pieces.by_ref().take(width(c)).collect();
        if is_newer_case(c) {
            out.push(c);
        } else {
            out.push_str(&piece);
        }
    }
    out
}

fn is_newer_case(c: char) -> bool {
    NEWER_CASE
        .iter()
        .any(|(first, last)| (*first..=*last).contains(&c))
}

/// The characters Rust's Unicode (17.0.0 in Rust 1.99) maps to another case and Python 3.12's
/// Unicode 15.0.0 does not, as ranges: found by comparing `str.lower`, `str.upper` and
/// `str.capitalize` of every code point in both. Python leaves them as they are; so does this
/// module. A test fails when Rust's Unicode version changes, so the list is made again then.
const NEWER_CASE: [(char, char); 10] = [
    ('\u{19b}', '\u{19b}'),
    ('\u{264}', '\u{264}'),
    ('\u{1c89}', '\u{1c8a}'),
    ('\u{a7cb}', '\u{a7cf}'),
    ('\u{a7d2}', '\u{a7d5}'),
    ('\u{a7da}', '\u{a7dc}'),
    ('\u{10d50}', '\u{10d65}'),
    ('\u{10d70}', '\u{10d85}'),
    ('\u{16ea0}', '\u{16eb8}'),
    ('\u{16ebb}', '\u{16ed3}'),
];

/// `c.title()` for one character: its title case, which differs from its upper case only for the
/// characters in [`TITLE_CASE`].
fn title_case(c: char) -> String {
    if is_newer_case(c) {
        return c.to_string();
    }
    match TITLE_CASE.binary_search_by_key(&c, |(from, _)| *from) {
        Ok(index) => TITLE_CASE.get(index).map_or_else(
            || c.to_uppercase().collect(),
            |(_, title)| (*title).to_string(),
        ),
        Err(_) => c.to_uppercase().collect(),
    }
}

/// `c.isspace()` for one character. Python's whitespace includes `\x1c` to `\x1f`, which Rust's
/// `char::is_whitespace` does not.
pub fn is_space(c: char) -> bool {
    pyfmt::is_space(c)
}

/// `c.isdecimal()` for one character: a decimal digit of any script, Unicode 15.0.0's category
/// `Nd`. It is also what `\d` matches in a Python `re` pattern over text.
pub fn is_decimal(c: char) -> bool {
    in_ranges(&DECIMAL, c)
}

/// `c.isalnum() or c == "_"` for one character: what `\w` matches in a Python `re` pattern over
/// text, and so where `\b` falls. Letters and numbers are Unicode 15.0.0's (`isalpha`,
/// `isdecimal`, `isdigit` and `isnumeric`), not `char::is_alphanumeric`'s, which counts some marks
/// as letters and knows Unicode 17.0.0.
pub fn is_word(c: char) -> bool {
    c == '_' || in_ranges(&ALNUM, c)
}

fn in_ranges(ranges: &[(char, char)], c: char) -> bool {
    ranges
        .binary_search_by(|(first, last)| {
            if *last < c {
                Ordering::Less
            } else if *first > c {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}

/// The characters Python 3.12 calls decimal digits (`str.isdecimal`, Unicode 15.0.0), as ranges.
#[rustfmt::skip]
const DECIMAL: [(char, char); 64] = [
    ('\u{30}', '\u{39}'), ('\u{660}', '\u{669}'), ('\u{6f0}', '\u{6f9}'),
    ('\u{7c0}', '\u{7c9}'), ('\u{966}', '\u{96f}'), ('\u{9e6}', '\u{9ef}'),
    ('\u{a66}', '\u{a6f}'), ('\u{ae6}', '\u{aef}'), ('\u{b66}', '\u{b6f}'),
    ('\u{be6}', '\u{bef}'), ('\u{c66}', '\u{c6f}'), ('\u{ce6}', '\u{cef}'),
    ('\u{d66}', '\u{d6f}'), ('\u{de6}', '\u{def}'), ('\u{e50}', '\u{e59}'),
    ('\u{ed0}', '\u{ed9}'), ('\u{f20}', '\u{f29}'), ('\u{1040}', '\u{1049}'),
    ('\u{1090}', '\u{1099}'), ('\u{17e0}', '\u{17e9}'), ('\u{1810}', '\u{1819}'),
    ('\u{1946}', '\u{194f}'), ('\u{19d0}', '\u{19d9}'), ('\u{1a80}', '\u{1a89}'),
    ('\u{1a90}', '\u{1a99}'), ('\u{1b50}', '\u{1b59}'), ('\u{1bb0}', '\u{1bb9}'),
    ('\u{1c40}', '\u{1c49}'), ('\u{1c50}', '\u{1c59}'), ('\u{a620}', '\u{a629}'),
    ('\u{a8d0}', '\u{a8d9}'), ('\u{a900}', '\u{a909}'), ('\u{a9d0}', '\u{a9d9}'),
    ('\u{a9f0}', '\u{a9f9}'), ('\u{aa50}', '\u{aa59}'), ('\u{abf0}', '\u{abf9}'),
    ('\u{ff10}', '\u{ff19}'), ('\u{104a0}', '\u{104a9}'), ('\u{10d30}', '\u{10d39}'),
    ('\u{11066}', '\u{1106f}'), ('\u{110f0}', '\u{110f9}'), ('\u{11136}', '\u{1113f}'),
    ('\u{111d0}', '\u{111d9}'), ('\u{112f0}', '\u{112f9}'), ('\u{11450}', '\u{11459}'),
    ('\u{114d0}', '\u{114d9}'), ('\u{11650}', '\u{11659}'), ('\u{116c0}', '\u{116c9}'),
    ('\u{11730}', '\u{11739}'), ('\u{118e0}', '\u{118e9}'), ('\u{11950}', '\u{11959}'),
    ('\u{11c50}', '\u{11c59}'), ('\u{11d50}', '\u{11d59}'), ('\u{11da0}', '\u{11da9}'),
    ('\u{11f50}', '\u{11f59}'), ('\u{16a60}', '\u{16a69}'), ('\u{16ac0}', '\u{16ac9}'),
    ('\u{16b50}', '\u{16b59}'), ('\u{1d7ce}', '\u{1d7ff}'), ('\u{1e140}', '\u{1e149}'),
    ('\u{1e2f0}', '\u{1e2f9}'), ('\u{1e4f0}', '\u{1e4f9}'), ('\u{1e950}', '\u{1e959}'),
    ('\u{1fbf0}', '\u{1fbf9}'),
];

/// The characters Python 3.12 calls letters or numbers (`str.isalnum`, Unicode 15.0.0), as ranges.
#[rustfmt::skip]
const ALNUM: [(char, char); 747] = [
    ('\u{30}', '\u{39}'), ('\u{41}', '\u{5a}'), ('\u{61}', '\u{7a}'),
    ('\u{aa}', '\u{aa}'), ('\u{b2}', '\u{b3}'), ('\u{b5}', '\u{b5}'),
    ('\u{b9}', '\u{ba}'), ('\u{bc}', '\u{be}'), ('\u{c0}', '\u{d6}'),
    ('\u{d8}', '\u{f6}'), ('\u{f8}', '\u{2c1}'), ('\u{2c6}', '\u{2d1}'),
    ('\u{2e0}', '\u{2e4}'), ('\u{2ec}', '\u{2ec}'), ('\u{2ee}', '\u{2ee}'),
    ('\u{370}', '\u{374}'), ('\u{376}', '\u{377}'), ('\u{37a}', '\u{37d}'),
    ('\u{37f}', '\u{37f}'), ('\u{386}', '\u{386}'), ('\u{388}', '\u{38a}'),
    ('\u{38c}', '\u{38c}'), ('\u{38e}', '\u{3a1}'), ('\u{3a3}', '\u{3f5}'),
    ('\u{3f7}', '\u{481}'), ('\u{48a}', '\u{52f}'), ('\u{531}', '\u{556}'),
    ('\u{559}', '\u{559}'), ('\u{560}', '\u{588}'), ('\u{5d0}', '\u{5ea}'),
    ('\u{5ef}', '\u{5f2}'), ('\u{620}', '\u{64a}'), ('\u{660}', '\u{669}'),
    ('\u{66e}', '\u{66f}'), ('\u{671}', '\u{6d3}'), ('\u{6d5}', '\u{6d5}'),
    ('\u{6e5}', '\u{6e6}'), ('\u{6ee}', '\u{6fc}'), ('\u{6ff}', '\u{6ff}'),
    ('\u{710}', '\u{710}'), ('\u{712}', '\u{72f}'), ('\u{74d}', '\u{7a5}'),
    ('\u{7b1}', '\u{7b1}'), ('\u{7c0}', '\u{7ea}'), ('\u{7f4}', '\u{7f5}'),
    ('\u{7fa}', '\u{7fa}'), ('\u{800}', '\u{815}'), ('\u{81a}', '\u{81a}'),
    ('\u{824}', '\u{824}'), ('\u{828}', '\u{828}'), ('\u{840}', '\u{858}'),
    ('\u{860}', '\u{86a}'), ('\u{870}', '\u{887}'), ('\u{889}', '\u{88e}'),
    ('\u{8a0}', '\u{8c9}'), ('\u{904}', '\u{939}'), ('\u{93d}', '\u{93d}'),
    ('\u{950}', '\u{950}'), ('\u{958}', '\u{961}'), ('\u{966}', '\u{96f}'),
    ('\u{971}', '\u{980}'), ('\u{985}', '\u{98c}'), ('\u{98f}', '\u{990}'),
    ('\u{993}', '\u{9a8}'), ('\u{9aa}', '\u{9b0}'), ('\u{9b2}', '\u{9b2}'),
    ('\u{9b6}', '\u{9b9}'), ('\u{9bd}', '\u{9bd}'), ('\u{9ce}', '\u{9ce}'),
    ('\u{9dc}', '\u{9dd}'), ('\u{9df}', '\u{9e1}'), ('\u{9e6}', '\u{9f1}'),
    ('\u{9f4}', '\u{9f9}'), ('\u{9fc}', '\u{9fc}'), ('\u{a05}', '\u{a0a}'),
    ('\u{a0f}', '\u{a10}'), ('\u{a13}', '\u{a28}'), ('\u{a2a}', '\u{a30}'),
    ('\u{a32}', '\u{a33}'), ('\u{a35}', '\u{a36}'), ('\u{a38}', '\u{a39}'),
    ('\u{a59}', '\u{a5c}'), ('\u{a5e}', '\u{a5e}'), ('\u{a66}', '\u{a6f}'),
    ('\u{a72}', '\u{a74}'), ('\u{a85}', '\u{a8d}'), ('\u{a8f}', '\u{a91}'),
    ('\u{a93}', '\u{aa8}'), ('\u{aaa}', '\u{ab0}'), ('\u{ab2}', '\u{ab3}'),
    ('\u{ab5}', '\u{ab9}'), ('\u{abd}', '\u{abd}'), ('\u{ad0}', '\u{ad0}'),
    ('\u{ae0}', '\u{ae1}'), ('\u{ae6}', '\u{aef}'), ('\u{af9}', '\u{af9}'),
    ('\u{b05}', '\u{b0c}'), ('\u{b0f}', '\u{b10}'), ('\u{b13}', '\u{b28}'),
    ('\u{b2a}', '\u{b30}'), ('\u{b32}', '\u{b33}'), ('\u{b35}', '\u{b39}'),
    ('\u{b3d}', '\u{b3d}'), ('\u{b5c}', '\u{b5d}'), ('\u{b5f}', '\u{b61}'),
    ('\u{b66}', '\u{b6f}'), ('\u{b71}', '\u{b77}'), ('\u{b83}', '\u{b83}'),
    ('\u{b85}', '\u{b8a}'), ('\u{b8e}', '\u{b90}'), ('\u{b92}', '\u{b95}'),
    ('\u{b99}', '\u{b9a}'), ('\u{b9c}', '\u{b9c}'), ('\u{b9e}', '\u{b9f}'),
    ('\u{ba3}', '\u{ba4}'), ('\u{ba8}', '\u{baa}'), ('\u{bae}', '\u{bb9}'),
    ('\u{bd0}', '\u{bd0}'), ('\u{be6}', '\u{bf2}'), ('\u{c05}', '\u{c0c}'),
    ('\u{c0e}', '\u{c10}'), ('\u{c12}', '\u{c28}'), ('\u{c2a}', '\u{c39}'),
    ('\u{c3d}', '\u{c3d}'), ('\u{c58}', '\u{c5a}'), ('\u{c5d}', '\u{c5d}'),
    ('\u{c60}', '\u{c61}'), ('\u{c66}', '\u{c6f}'), ('\u{c78}', '\u{c7e}'),
    ('\u{c80}', '\u{c80}'), ('\u{c85}', '\u{c8c}'), ('\u{c8e}', '\u{c90}'),
    ('\u{c92}', '\u{ca8}'), ('\u{caa}', '\u{cb3}'), ('\u{cb5}', '\u{cb9}'),
    ('\u{cbd}', '\u{cbd}'), ('\u{cdd}', '\u{cde}'), ('\u{ce0}', '\u{ce1}'),
    ('\u{ce6}', '\u{cef}'), ('\u{cf1}', '\u{cf2}'), ('\u{d04}', '\u{d0c}'),
    ('\u{d0e}', '\u{d10}'), ('\u{d12}', '\u{d3a}'), ('\u{d3d}', '\u{d3d}'),
    ('\u{d4e}', '\u{d4e}'), ('\u{d54}', '\u{d56}'), ('\u{d58}', '\u{d61}'),
    ('\u{d66}', '\u{d78}'), ('\u{d7a}', '\u{d7f}'), ('\u{d85}', '\u{d96}'),
    ('\u{d9a}', '\u{db1}'), ('\u{db3}', '\u{dbb}'), ('\u{dbd}', '\u{dbd}'),
    ('\u{dc0}', '\u{dc6}'), ('\u{de6}', '\u{def}'), ('\u{e01}', '\u{e30}'),
    ('\u{e32}', '\u{e33}'), ('\u{e40}', '\u{e46}'), ('\u{e50}', '\u{e59}'),
    ('\u{e81}', '\u{e82}'), ('\u{e84}', '\u{e84}'), ('\u{e86}', '\u{e8a}'),
    ('\u{e8c}', '\u{ea3}'), ('\u{ea5}', '\u{ea5}'), ('\u{ea7}', '\u{eb0}'),
    ('\u{eb2}', '\u{eb3}'), ('\u{ebd}', '\u{ebd}'), ('\u{ec0}', '\u{ec4}'),
    ('\u{ec6}', '\u{ec6}'), ('\u{ed0}', '\u{ed9}'), ('\u{edc}', '\u{edf}'),
    ('\u{f00}', '\u{f00}'), ('\u{f20}', '\u{f33}'), ('\u{f40}', '\u{f47}'),
    ('\u{f49}', '\u{f6c}'), ('\u{f88}', '\u{f8c}'), ('\u{1000}', '\u{102a}'),
    ('\u{103f}', '\u{1049}'), ('\u{1050}', '\u{1055}'), ('\u{105a}', '\u{105d}'),
    ('\u{1061}', '\u{1061}'), ('\u{1065}', '\u{1066}'), ('\u{106e}', '\u{1070}'),
    ('\u{1075}', '\u{1081}'), ('\u{108e}', '\u{108e}'), ('\u{1090}', '\u{1099}'),
    ('\u{10a0}', '\u{10c5}'), ('\u{10c7}', '\u{10c7}'), ('\u{10cd}', '\u{10cd}'),
    ('\u{10d0}', '\u{10fa}'), ('\u{10fc}', '\u{1248}'), ('\u{124a}', '\u{124d}'),
    ('\u{1250}', '\u{1256}'), ('\u{1258}', '\u{1258}'), ('\u{125a}', '\u{125d}'),
    ('\u{1260}', '\u{1288}'), ('\u{128a}', '\u{128d}'), ('\u{1290}', '\u{12b0}'),
    ('\u{12b2}', '\u{12b5}'), ('\u{12b8}', '\u{12be}'), ('\u{12c0}', '\u{12c0}'),
    ('\u{12c2}', '\u{12c5}'), ('\u{12c8}', '\u{12d6}'), ('\u{12d8}', '\u{1310}'),
    ('\u{1312}', '\u{1315}'), ('\u{1318}', '\u{135a}'), ('\u{1369}', '\u{137c}'),
    ('\u{1380}', '\u{138f}'), ('\u{13a0}', '\u{13f5}'), ('\u{13f8}', '\u{13fd}'),
    ('\u{1401}', '\u{166c}'), ('\u{166f}', '\u{167f}'), ('\u{1681}', '\u{169a}'),
    ('\u{16a0}', '\u{16ea}'), ('\u{16ee}', '\u{16f8}'), ('\u{1700}', '\u{1711}'),
    ('\u{171f}', '\u{1731}'), ('\u{1740}', '\u{1751}'), ('\u{1760}', '\u{176c}'),
    ('\u{176e}', '\u{1770}'), ('\u{1780}', '\u{17b3}'), ('\u{17d7}', '\u{17d7}'),
    ('\u{17dc}', '\u{17dc}'), ('\u{17e0}', '\u{17e9}'), ('\u{17f0}', '\u{17f9}'),
    ('\u{1810}', '\u{1819}'), ('\u{1820}', '\u{1878}'), ('\u{1880}', '\u{1884}'),
    ('\u{1887}', '\u{18a8}'), ('\u{18aa}', '\u{18aa}'), ('\u{18b0}', '\u{18f5}'),
    ('\u{1900}', '\u{191e}'), ('\u{1946}', '\u{196d}'), ('\u{1970}', '\u{1974}'),
    ('\u{1980}', '\u{19ab}'), ('\u{19b0}', '\u{19c9}'), ('\u{19d0}', '\u{19da}'),
    ('\u{1a00}', '\u{1a16}'), ('\u{1a20}', '\u{1a54}'), ('\u{1a80}', '\u{1a89}'),
    ('\u{1a90}', '\u{1a99}'), ('\u{1aa7}', '\u{1aa7}'), ('\u{1b05}', '\u{1b33}'),
    ('\u{1b45}', '\u{1b4c}'), ('\u{1b50}', '\u{1b59}'), ('\u{1b83}', '\u{1ba0}'),
    ('\u{1bae}', '\u{1be5}'), ('\u{1c00}', '\u{1c23}'), ('\u{1c40}', '\u{1c49}'),
    ('\u{1c4d}', '\u{1c7d}'), ('\u{1c80}', '\u{1c88}'), ('\u{1c90}', '\u{1cba}'),
    ('\u{1cbd}', '\u{1cbf}'), ('\u{1ce9}', '\u{1cec}'), ('\u{1cee}', '\u{1cf3}'),
    ('\u{1cf5}', '\u{1cf6}'), ('\u{1cfa}', '\u{1cfa}'), ('\u{1d00}', '\u{1dbf}'),
    ('\u{1e00}', '\u{1f15}'), ('\u{1f18}', '\u{1f1d}'), ('\u{1f20}', '\u{1f45}'),
    ('\u{1f48}', '\u{1f4d}'), ('\u{1f50}', '\u{1f57}'), ('\u{1f59}', '\u{1f59}'),
    ('\u{1f5b}', '\u{1f5b}'), ('\u{1f5d}', '\u{1f5d}'), ('\u{1f5f}', '\u{1f7d}'),
    ('\u{1f80}', '\u{1fb4}'), ('\u{1fb6}', '\u{1fbc}'), ('\u{1fbe}', '\u{1fbe}'),
    ('\u{1fc2}', '\u{1fc4}'), ('\u{1fc6}', '\u{1fcc}'), ('\u{1fd0}', '\u{1fd3}'),
    ('\u{1fd6}', '\u{1fdb}'), ('\u{1fe0}', '\u{1fec}'), ('\u{1ff2}', '\u{1ff4}'),
    ('\u{1ff6}', '\u{1ffc}'), ('\u{2070}', '\u{2071}'), ('\u{2074}', '\u{2079}'),
    ('\u{207f}', '\u{2089}'), ('\u{2090}', '\u{209c}'), ('\u{2102}', '\u{2102}'),
    ('\u{2107}', '\u{2107}'), ('\u{210a}', '\u{2113}'), ('\u{2115}', '\u{2115}'),
    ('\u{2119}', '\u{211d}'), ('\u{2124}', '\u{2124}'), ('\u{2126}', '\u{2126}'),
    ('\u{2128}', '\u{2128}'), ('\u{212a}', '\u{212d}'), ('\u{212f}', '\u{2139}'),
    ('\u{213c}', '\u{213f}'), ('\u{2145}', '\u{2149}'), ('\u{214e}', '\u{214e}'),
    ('\u{2150}', '\u{2189}'), ('\u{2460}', '\u{249b}'), ('\u{24ea}', '\u{24ff}'),
    ('\u{2776}', '\u{2793}'), ('\u{2c00}', '\u{2ce4}'), ('\u{2ceb}', '\u{2cee}'),
    ('\u{2cf2}', '\u{2cf3}'), ('\u{2cfd}', '\u{2cfd}'), ('\u{2d00}', '\u{2d25}'),
    ('\u{2d27}', '\u{2d27}'), ('\u{2d2d}', '\u{2d2d}'), ('\u{2d30}', '\u{2d67}'),
    ('\u{2d6f}', '\u{2d6f}'), ('\u{2d80}', '\u{2d96}'), ('\u{2da0}', '\u{2da6}'),
    ('\u{2da8}', '\u{2dae}'), ('\u{2db0}', '\u{2db6}'), ('\u{2db8}', '\u{2dbe}'),
    ('\u{2dc0}', '\u{2dc6}'), ('\u{2dc8}', '\u{2dce}'), ('\u{2dd0}', '\u{2dd6}'),
    ('\u{2dd8}', '\u{2dde}'), ('\u{2e2f}', '\u{2e2f}'), ('\u{3005}', '\u{3007}'),
    ('\u{3021}', '\u{3029}'), ('\u{3031}', '\u{3035}'), ('\u{3038}', '\u{303c}'),
    ('\u{3041}', '\u{3096}'), ('\u{309d}', '\u{309f}'), ('\u{30a1}', '\u{30fa}'),
    ('\u{30fc}', '\u{30ff}'), ('\u{3105}', '\u{312f}'), ('\u{3131}', '\u{318e}'),
    ('\u{3192}', '\u{3195}'), ('\u{31a0}', '\u{31bf}'), ('\u{31f0}', '\u{31ff}'),
    ('\u{3220}', '\u{3229}'), ('\u{3248}', '\u{324f}'), ('\u{3251}', '\u{325f}'),
    ('\u{3280}', '\u{3289}'), ('\u{32b1}', '\u{32bf}'), ('\u{3400}', '\u{4dbf}'),
    ('\u{4e00}', '\u{a48c}'), ('\u{a4d0}', '\u{a4fd}'), ('\u{a500}', '\u{a60c}'),
    ('\u{a610}', '\u{a62b}'), ('\u{a640}', '\u{a66e}'), ('\u{a67f}', '\u{a69d}'),
    ('\u{a6a0}', '\u{a6ef}'), ('\u{a717}', '\u{a71f}'), ('\u{a722}', '\u{a788}'),
    ('\u{a78b}', '\u{a7ca}'), ('\u{a7d0}', '\u{a7d1}'), ('\u{a7d3}', '\u{a7d3}'),
    ('\u{a7d5}', '\u{a7d9}'), ('\u{a7f2}', '\u{a801}'), ('\u{a803}', '\u{a805}'),
    ('\u{a807}', '\u{a80a}'), ('\u{a80c}', '\u{a822}'), ('\u{a830}', '\u{a835}'),
    ('\u{a840}', '\u{a873}'), ('\u{a882}', '\u{a8b3}'), ('\u{a8d0}', '\u{a8d9}'),
    ('\u{a8f2}', '\u{a8f7}'), ('\u{a8fb}', '\u{a8fb}'), ('\u{a8fd}', '\u{a8fe}'),
    ('\u{a900}', '\u{a925}'), ('\u{a930}', '\u{a946}'), ('\u{a960}', '\u{a97c}'),
    ('\u{a984}', '\u{a9b2}'), ('\u{a9cf}', '\u{a9d9}'), ('\u{a9e0}', '\u{a9e4}'),
    ('\u{a9e6}', '\u{a9fe}'), ('\u{aa00}', '\u{aa28}'), ('\u{aa40}', '\u{aa42}'),
    ('\u{aa44}', '\u{aa4b}'), ('\u{aa50}', '\u{aa59}'), ('\u{aa60}', '\u{aa76}'),
    ('\u{aa7a}', '\u{aa7a}'), ('\u{aa7e}', '\u{aaaf}'), ('\u{aab1}', '\u{aab1}'),
    ('\u{aab5}', '\u{aab6}'), ('\u{aab9}', '\u{aabd}'), ('\u{aac0}', '\u{aac0}'),
    ('\u{aac2}', '\u{aac2}'), ('\u{aadb}', '\u{aadd}'), ('\u{aae0}', '\u{aaea}'),
    ('\u{aaf2}', '\u{aaf4}'), ('\u{ab01}', '\u{ab06}'), ('\u{ab09}', '\u{ab0e}'),
    ('\u{ab11}', '\u{ab16}'), ('\u{ab20}', '\u{ab26}'), ('\u{ab28}', '\u{ab2e}'),
    ('\u{ab30}', '\u{ab5a}'), ('\u{ab5c}', '\u{ab69}'), ('\u{ab70}', '\u{abe2}'),
    ('\u{abf0}', '\u{abf9}'), ('\u{ac00}', '\u{d7a3}'), ('\u{d7b0}', '\u{d7c6}'),
    ('\u{d7cb}', '\u{d7fb}'), ('\u{f900}', '\u{fa6d}'), ('\u{fa70}', '\u{fad9}'),
    ('\u{fb00}', '\u{fb06}'), ('\u{fb13}', '\u{fb17}'), ('\u{fb1d}', '\u{fb1d}'),
    ('\u{fb1f}', '\u{fb28}'), ('\u{fb2a}', '\u{fb36}'), ('\u{fb38}', '\u{fb3c}'),
    ('\u{fb3e}', '\u{fb3e}'), ('\u{fb40}', '\u{fb41}'), ('\u{fb43}', '\u{fb44}'),
    ('\u{fb46}', '\u{fbb1}'), ('\u{fbd3}', '\u{fd3d}'), ('\u{fd50}', '\u{fd8f}'),
    ('\u{fd92}', '\u{fdc7}'), ('\u{fdf0}', '\u{fdfb}'), ('\u{fe70}', '\u{fe74}'),
    ('\u{fe76}', '\u{fefc}'), ('\u{ff10}', '\u{ff19}'), ('\u{ff21}', '\u{ff3a}'),
    ('\u{ff41}', '\u{ff5a}'), ('\u{ff66}', '\u{ffbe}'), ('\u{ffc2}', '\u{ffc7}'),
    ('\u{ffca}', '\u{ffcf}'), ('\u{ffd2}', '\u{ffd7}'), ('\u{ffda}', '\u{ffdc}'),
    ('\u{10000}', '\u{1000b}'), ('\u{1000d}', '\u{10026}'), ('\u{10028}', '\u{1003a}'),
    ('\u{1003c}', '\u{1003d}'), ('\u{1003f}', '\u{1004d}'), ('\u{10050}', '\u{1005d}'),
    ('\u{10080}', '\u{100fa}'), ('\u{10107}', '\u{10133}'), ('\u{10140}', '\u{10178}'),
    ('\u{1018a}', '\u{1018b}'), ('\u{10280}', '\u{1029c}'), ('\u{102a0}', '\u{102d0}'),
    ('\u{102e1}', '\u{102fb}'), ('\u{10300}', '\u{10323}'), ('\u{1032d}', '\u{1034a}'),
    ('\u{10350}', '\u{10375}'), ('\u{10380}', '\u{1039d}'), ('\u{103a0}', '\u{103c3}'),
    ('\u{103c8}', '\u{103cf}'), ('\u{103d1}', '\u{103d5}'), ('\u{10400}', '\u{1049d}'),
    ('\u{104a0}', '\u{104a9}'), ('\u{104b0}', '\u{104d3}'), ('\u{104d8}', '\u{104fb}'),
    ('\u{10500}', '\u{10527}'), ('\u{10530}', '\u{10563}'), ('\u{10570}', '\u{1057a}'),
    ('\u{1057c}', '\u{1058a}'), ('\u{1058c}', '\u{10592}'), ('\u{10594}', '\u{10595}'),
    ('\u{10597}', '\u{105a1}'), ('\u{105a3}', '\u{105b1}'), ('\u{105b3}', '\u{105b9}'),
    ('\u{105bb}', '\u{105bc}'), ('\u{10600}', '\u{10736}'), ('\u{10740}', '\u{10755}'),
    ('\u{10760}', '\u{10767}'), ('\u{10780}', '\u{10785}'), ('\u{10787}', '\u{107b0}'),
    ('\u{107b2}', '\u{107ba}'), ('\u{10800}', '\u{10805}'), ('\u{10808}', '\u{10808}'),
    ('\u{1080a}', '\u{10835}'), ('\u{10837}', '\u{10838}'), ('\u{1083c}', '\u{1083c}'),
    ('\u{1083f}', '\u{10855}'), ('\u{10858}', '\u{10876}'), ('\u{10879}', '\u{1089e}'),
    ('\u{108a7}', '\u{108af}'), ('\u{108e0}', '\u{108f2}'), ('\u{108f4}', '\u{108f5}'),
    ('\u{108fb}', '\u{1091b}'), ('\u{10920}', '\u{10939}'), ('\u{10980}', '\u{109b7}'),
    ('\u{109bc}', '\u{109cf}'), ('\u{109d2}', '\u{10a00}'), ('\u{10a10}', '\u{10a13}'),
    ('\u{10a15}', '\u{10a17}'), ('\u{10a19}', '\u{10a35}'), ('\u{10a40}', '\u{10a48}'),
    ('\u{10a60}', '\u{10a7e}'), ('\u{10a80}', '\u{10a9f}'), ('\u{10ac0}', '\u{10ac7}'),
    ('\u{10ac9}', '\u{10ae4}'), ('\u{10aeb}', '\u{10aef}'), ('\u{10b00}', '\u{10b35}'),
    ('\u{10b40}', '\u{10b55}'), ('\u{10b58}', '\u{10b72}'), ('\u{10b78}', '\u{10b91}'),
    ('\u{10ba9}', '\u{10baf}'), ('\u{10c00}', '\u{10c48}'), ('\u{10c80}', '\u{10cb2}'),
    ('\u{10cc0}', '\u{10cf2}'), ('\u{10cfa}', '\u{10d23}'), ('\u{10d30}', '\u{10d39}'),
    ('\u{10e60}', '\u{10e7e}'), ('\u{10e80}', '\u{10ea9}'), ('\u{10eb0}', '\u{10eb1}'),
    ('\u{10f00}', '\u{10f27}'), ('\u{10f30}', '\u{10f45}'), ('\u{10f51}', '\u{10f54}'),
    ('\u{10f70}', '\u{10f81}'), ('\u{10fb0}', '\u{10fcb}'), ('\u{10fe0}', '\u{10ff6}'),
    ('\u{11003}', '\u{11037}'), ('\u{11052}', '\u{1106f}'), ('\u{11071}', '\u{11072}'),
    ('\u{11075}', '\u{11075}'), ('\u{11083}', '\u{110af}'), ('\u{110d0}', '\u{110e8}'),
    ('\u{110f0}', '\u{110f9}'), ('\u{11103}', '\u{11126}'), ('\u{11136}', '\u{1113f}'),
    ('\u{11144}', '\u{11144}'), ('\u{11147}', '\u{11147}'), ('\u{11150}', '\u{11172}'),
    ('\u{11176}', '\u{11176}'), ('\u{11183}', '\u{111b2}'), ('\u{111c1}', '\u{111c4}'),
    ('\u{111d0}', '\u{111da}'), ('\u{111dc}', '\u{111dc}'), ('\u{111e1}', '\u{111f4}'),
    ('\u{11200}', '\u{11211}'), ('\u{11213}', '\u{1122b}'), ('\u{1123f}', '\u{11240}'),
    ('\u{11280}', '\u{11286}'), ('\u{11288}', '\u{11288}'), ('\u{1128a}', '\u{1128d}'),
    ('\u{1128f}', '\u{1129d}'), ('\u{1129f}', '\u{112a8}'), ('\u{112b0}', '\u{112de}'),
    ('\u{112f0}', '\u{112f9}'), ('\u{11305}', '\u{1130c}'), ('\u{1130f}', '\u{11310}'),
    ('\u{11313}', '\u{11328}'), ('\u{1132a}', '\u{11330}'), ('\u{11332}', '\u{11333}'),
    ('\u{11335}', '\u{11339}'), ('\u{1133d}', '\u{1133d}'), ('\u{11350}', '\u{11350}'),
    ('\u{1135d}', '\u{11361}'), ('\u{11400}', '\u{11434}'), ('\u{11447}', '\u{1144a}'),
    ('\u{11450}', '\u{11459}'), ('\u{1145f}', '\u{11461}'), ('\u{11480}', '\u{114af}'),
    ('\u{114c4}', '\u{114c5}'), ('\u{114c7}', '\u{114c7}'), ('\u{114d0}', '\u{114d9}'),
    ('\u{11580}', '\u{115ae}'), ('\u{115d8}', '\u{115db}'), ('\u{11600}', '\u{1162f}'),
    ('\u{11644}', '\u{11644}'), ('\u{11650}', '\u{11659}'), ('\u{11680}', '\u{116aa}'),
    ('\u{116b8}', '\u{116b8}'), ('\u{116c0}', '\u{116c9}'), ('\u{11700}', '\u{1171a}'),
    ('\u{11730}', '\u{1173b}'), ('\u{11740}', '\u{11746}'), ('\u{11800}', '\u{1182b}'),
    ('\u{118a0}', '\u{118f2}'), ('\u{118ff}', '\u{11906}'), ('\u{11909}', '\u{11909}'),
    ('\u{1190c}', '\u{11913}'), ('\u{11915}', '\u{11916}'), ('\u{11918}', '\u{1192f}'),
    ('\u{1193f}', '\u{1193f}'), ('\u{11941}', '\u{11941}'), ('\u{11950}', '\u{11959}'),
    ('\u{119a0}', '\u{119a7}'), ('\u{119aa}', '\u{119d0}'), ('\u{119e1}', '\u{119e1}'),
    ('\u{119e3}', '\u{119e3}'), ('\u{11a00}', '\u{11a00}'), ('\u{11a0b}', '\u{11a32}'),
    ('\u{11a3a}', '\u{11a3a}'), ('\u{11a50}', '\u{11a50}'), ('\u{11a5c}', '\u{11a89}'),
    ('\u{11a9d}', '\u{11a9d}'), ('\u{11ab0}', '\u{11af8}'), ('\u{11c00}', '\u{11c08}'),
    ('\u{11c0a}', '\u{11c2e}'), ('\u{11c40}', '\u{11c40}'), ('\u{11c50}', '\u{11c6c}'),
    ('\u{11c72}', '\u{11c8f}'), ('\u{11d00}', '\u{11d06}'), ('\u{11d08}', '\u{11d09}'),
    ('\u{11d0b}', '\u{11d30}'), ('\u{11d46}', '\u{11d46}'), ('\u{11d50}', '\u{11d59}'),
    ('\u{11d60}', '\u{11d65}'), ('\u{11d67}', '\u{11d68}'), ('\u{11d6a}', '\u{11d89}'),
    ('\u{11d98}', '\u{11d98}'), ('\u{11da0}', '\u{11da9}'), ('\u{11ee0}', '\u{11ef2}'),
    ('\u{11f02}', '\u{11f02}'), ('\u{11f04}', '\u{11f10}'), ('\u{11f12}', '\u{11f33}'),
    ('\u{11f50}', '\u{11f59}'), ('\u{11fb0}', '\u{11fb0}'), ('\u{11fc0}', '\u{11fd4}'),
    ('\u{12000}', '\u{12399}'), ('\u{12400}', '\u{1246e}'), ('\u{12480}', '\u{12543}'),
    ('\u{12f90}', '\u{12ff0}'), ('\u{13000}', '\u{1342f}'), ('\u{13441}', '\u{13446}'),
    ('\u{14400}', '\u{14646}'), ('\u{16800}', '\u{16a38}'), ('\u{16a40}', '\u{16a5e}'),
    ('\u{16a60}', '\u{16a69}'), ('\u{16a70}', '\u{16abe}'), ('\u{16ac0}', '\u{16ac9}'),
    ('\u{16ad0}', '\u{16aed}'), ('\u{16b00}', '\u{16b2f}'), ('\u{16b40}', '\u{16b43}'),
    ('\u{16b50}', '\u{16b59}'), ('\u{16b5b}', '\u{16b61}'), ('\u{16b63}', '\u{16b77}'),
    ('\u{16b7d}', '\u{16b8f}'), ('\u{16e40}', '\u{16e96}'), ('\u{16f00}', '\u{16f4a}'),
    ('\u{16f50}', '\u{16f50}'), ('\u{16f93}', '\u{16f9f}'), ('\u{16fe0}', '\u{16fe1}'),
    ('\u{16fe3}', '\u{16fe3}'), ('\u{17000}', '\u{187f7}'), ('\u{18800}', '\u{18cd5}'),
    ('\u{18d00}', '\u{18d08}'), ('\u{1aff0}', '\u{1aff3}'), ('\u{1aff5}', '\u{1affb}'),
    ('\u{1affd}', '\u{1affe}'), ('\u{1b000}', '\u{1b122}'), ('\u{1b132}', '\u{1b132}'),
    ('\u{1b150}', '\u{1b152}'), ('\u{1b155}', '\u{1b155}'), ('\u{1b164}', '\u{1b167}'),
    ('\u{1b170}', '\u{1b2fb}'), ('\u{1bc00}', '\u{1bc6a}'), ('\u{1bc70}', '\u{1bc7c}'),
    ('\u{1bc80}', '\u{1bc88}'), ('\u{1bc90}', '\u{1bc99}'), ('\u{1d2c0}', '\u{1d2d3}'),
    ('\u{1d2e0}', '\u{1d2f3}'), ('\u{1d360}', '\u{1d378}'), ('\u{1d400}', '\u{1d454}'),
    ('\u{1d456}', '\u{1d49c}'), ('\u{1d49e}', '\u{1d49f}'), ('\u{1d4a2}', '\u{1d4a2}'),
    ('\u{1d4a5}', '\u{1d4a6}'), ('\u{1d4a9}', '\u{1d4ac}'), ('\u{1d4ae}', '\u{1d4b9}'),
    ('\u{1d4bb}', '\u{1d4bb}'), ('\u{1d4bd}', '\u{1d4c3}'), ('\u{1d4c5}', '\u{1d505}'),
    ('\u{1d507}', '\u{1d50a}'), ('\u{1d50d}', '\u{1d514}'), ('\u{1d516}', '\u{1d51c}'),
    ('\u{1d51e}', '\u{1d539}'), ('\u{1d53b}', '\u{1d53e}'), ('\u{1d540}', '\u{1d544}'),
    ('\u{1d546}', '\u{1d546}'), ('\u{1d54a}', '\u{1d550}'), ('\u{1d552}', '\u{1d6a5}'),
    ('\u{1d6a8}', '\u{1d6c0}'), ('\u{1d6c2}', '\u{1d6da}'), ('\u{1d6dc}', '\u{1d6fa}'),
    ('\u{1d6fc}', '\u{1d714}'), ('\u{1d716}', '\u{1d734}'), ('\u{1d736}', '\u{1d74e}'),
    ('\u{1d750}', '\u{1d76e}'), ('\u{1d770}', '\u{1d788}'), ('\u{1d78a}', '\u{1d7a8}'),
    ('\u{1d7aa}', '\u{1d7c2}'), ('\u{1d7c4}', '\u{1d7cb}'), ('\u{1d7ce}', '\u{1d7ff}'),
    ('\u{1df00}', '\u{1df1e}'), ('\u{1df25}', '\u{1df2a}'), ('\u{1e030}', '\u{1e06d}'),
    ('\u{1e100}', '\u{1e12c}'), ('\u{1e137}', '\u{1e13d}'), ('\u{1e140}', '\u{1e149}'),
    ('\u{1e14e}', '\u{1e14e}'), ('\u{1e290}', '\u{1e2ad}'), ('\u{1e2c0}', '\u{1e2eb}'),
    ('\u{1e2f0}', '\u{1e2f9}'), ('\u{1e4d0}', '\u{1e4eb}'), ('\u{1e4f0}', '\u{1e4f9}'),
    ('\u{1e7e0}', '\u{1e7e6}'), ('\u{1e7e8}', '\u{1e7eb}'), ('\u{1e7ed}', '\u{1e7ee}'),
    ('\u{1e7f0}', '\u{1e7fe}'), ('\u{1e800}', '\u{1e8c4}'), ('\u{1e8c7}', '\u{1e8cf}'),
    ('\u{1e900}', '\u{1e943}'), ('\u{1e94b}', '\u{1e94b}'), ('\u{1e950}', '\u{1e959}'),
    ('\u{1ec71}', '\u{1ecab}'), ('\u{1ecad}', '\u{1ecaf}'), ('\u{1ecb1}', '\u{1ecb4}'),
    ('\u{1ed01}', '\u{1ed2d}'), ('\u{1ed2f}', '\u{1ed3d}'), ('\u{1ee00}', '\u{1ee03}'),
    ('\u{1ee05}', '\u{1ee1f}'), ('\u{1ee21}', '\u{1ee22}'), ('\u{1ee24}', '\u{1ee24}'),
    ('\u{1ee27}', '\u{1ee27}'), ('\u{1ee29}', '\u{1ee32}'), ('\u{1ee34}', '\u{1ee37}'),
    ('\u{1ee39}', '\u{1ee39}'), ('\u{1ee3b}', '\u{1ee3b}'), ('\u{1ee42}', '\u{1ee42}'),
    ('\u{1ee47}', '\u{1ee47}'), ('\u{1ee49}', '\u{1ee49}'), ('\u{1ee4b}', '\u{1ee4b}'),
    ('\u{1ee4d}', '\u{1ee4f}'), ('\u{1ee51}', '\u{1ee52}'), ('\u{1ee54}', '\u{1ee54}'),
    ('\u{1ee57}', '\u{1ee57}'), ('\u{1ee59}', '\u{1ee59}'), ('\u{1ee5b}', '\u{1ee5b}'),
    ('\u{1ee5d}', '\u{1ee5d}'), ('\u{1ee5f}', '\u{1ee5f}'), ('\u{1ee61}', '\u{1ee62}'),
    ('\u{1ee64}', '\u{1ee64}'), ('\u{1ee67}', '\u{1ee6a}'), ('\u{1ee6c}', '\u{1ee72}'),
    ('\u{1ee74}', '\u{1ee77}'), ('\u{1ee79}', '\u{1ee7c}'), ('\u{1ee7e}', '\u{1ee7e}'),
    ('\u{1ee80}', '\u{1ee89}'), ('\u{1ee8b}', '\u{1ee9b}'), ('\u{1eea1}', '\u{1eea3}'),
    ('\u{1eea5}', '\u{1eea9}'), ('\u{1eeab}', '\u{1eebb}'), ('\u{1f100}', '\u{1f10c}'),
    ('\u{1fbf0}', '\u{1fbf9}'), ('\u{20000}', '\u{2a6df}'), ('\u{2a700}', '\u{2b739}'),
    ('\u{2b740}', '\u{2b81d}'), ('\u{2b820}', '\u{2cea1}'), ('\u{2ceb0}', '\u{2ebe0}'),
    ('\u{2f800}', '\u{2fa1d}'), ('\u{30000}', '\u{3134a}'), ('\u{31350}', '\u{323af}'),
];

/// `s.strip()`, with no argument: Python's whitespace ([`is_space`]) cut from both ends.
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `s.lstrip()`, with no argument.
pub fn lstrip(s: &str) -> &str {
    s.trim_start_matches(is_space)
}

/// `s.rstrip()`, with no argument.
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// `s.split()`, with no argument: the runs between Python's whitespace, none of them empty.
pub fn split(s: &str) -> Vec<&str> {
    pyfmt::split_whitespace(s).collect()
}

/// `s.ljust(width)` and `format(s, f"<{width}")`: spaces after `s` up to `width` code points; a
/// longer `s` is kept whole. `None` past 2^20 spaces, which no card writes: Python adds them, or
/// raises `MemoryError` for more than memory holds.
pub fn ljust(s: &str, width: usize) -> Option<String> {
    let padding = width.saturating_sub(len(s));
    (padding <= LONGEST_PADDING).then(|| format!("{s}{}", " ".repeat(padding)))
}

/// `s.rjust(width)` and `format(s, f">{width}")`: spaces before `s` up to `width` code points.
/// `None` past 2^20 spaces, as [`ljust`].
pub fn rjust(s: &str, width: usize) -> Option<String> {
    let padding = width.saturating_sub(len(s));
    (padding <= LONGEST_PADDING).then(|| format!("{}{s}", " ".repeat(padding)))
}

/// `repr(s)` for a `str`: quoted as Python quotes it, with its escapes.
pub fn repr(s: &str) -> String {
    pyfmt::str_repr(s)
}

/// `str(value)` for the value `json.loads` makes of this JSON: `None`, `True`, `3`, `0.5`, the text
/// itself, or a list's or dict's `repr`.
pub fn str_of(value: &Json) -> String {
    match value {
        Json::Str(text) => text.clone(),
        other => repr_of(other),
    }
}

/// `repr(value)` for the value `json.loads` makes of this JSON.
fn repr_of(value: &Json) -> String {
    let joined = |parts: Vec<String>| parts.join(", ");
    match value {
        Json::Null => "None".to_string(),
        Json::Bool(true) => "True".to_string(),
        Json::Bool(false) => "False".to_string(),
        Json::Int(n) => n.to_string(),
        Json::Float(x) => float_text(*x),
        Json::Str(text) => repr(text),
        Json::Array(items) => format!("[{}]", joined(items.iter().map(repr_of).collect())),
        Json::Object(fields) => format!(
            "{{{}}}",
            joined(
                fields
                    .iter()
                    .map(|(key, item)| format!("{}: {}", repr(key), repr_of(item)))
                    .collect()
            )
        ),
    }
}

/// The title case of each character whose title case is not its upper case, sorted: Python 3.12's
/// `str.title()` of each, over `unicodedata` 15.0.0.
#[rustfmt::skip]
const TITLE_CASE: [(char, &str); 135] = [
    ('\u{df}', "Ss"), ('\u{1c4}', "\u{1c5}"), ('\u{1c5}', "\u{1c5}"), ('\u{1c6}', "\u{1c5}"),
    ('\u{1c7}', "\u{1c8}"), ('\u{1c8}', "\u{1c8}"), ('\u{1c9}', "\u{1c8}"), ('\u{1ca}', "\u{1cb}"),
    ('\u{1cb}', "\u{1cb}"), ('\u{1cc}', "\u{1cb}"), ('\u{1f1}', "\u{1f2}"), ('\u{1f2}', "\u{1f2}"),
    ('\u{1f3}', "\u{1f2}"), ('\u{587}', "\u{535}\u{582}"), ('\u{10d0}', "\u{10d0}"),
    ('\u{10d1}', "\u{10d1}"), ('\u{10d2}', "\u{10d2}"), ('\u{10d3}', "\u{10d3}"),
    ('\u{10d4}', "\u{10d4}"), ('\u{10d5}', "\u{10d5}"), ('\u{10d6}', "\u{10d6}"),
    ('\u{10d7}', "\u{10d7}"), ('\u{10d8}', "\u{10d8}"), ('\u{10d9}', "\u{10d9}"),
    ('\u{10da}', "\u{10da}"), ('\u{10db}', "\u{10db}"), ('\u{10dc}', "\u{10dc}"),
    ('\u{10dd}', "\u{10dd}"), ('\u{10de}', "\u{10de}"), ('\u{10df}', "\u{10df}"),
    ('\u{10e0}', "\u{10e0}"), ('\u{10e1}', "\u{10e1}"), ('\u{10e2}', "\u{10e2}"),
    ('\u{10e3}', "\u{10e3}"), ('\u{10e4}', "\u{10e4}"), ('\u{10e5}', "\u{10e5}"),
    ('\u{10e6}', "\u{10e6}"), ('\u{10e7}', "\u{10e7}"), ('\u{10e8}', "\u{10e8}"),
    ('\u{10e9}', "\u{10e9}"), ('\u{10ea}', "\u{10ea}"), ('\u{10eb}', "\u{10eb}"),
    ('\u{10ec}', "\u{10ec}"), ('\u{10ed}', "\u{10ed}"), ('\u{10ee}', "\u{10ee}"),
    ('\u{10ef}', "\u{10ef}"), ('\u{10f0}', "\u{10f0}"), ('\u{10f1}', "\u{10f1}"),
    ('\u{10f2}', "\u{10f2}"), ('\u{10f3}', "\u{10f3}"), ('\u{10f4}', "\u{10f4}"),
    ('\u{10f5}', "\u{10f5}"), ('\u{10f6}', "\u{10f6}"), ('\u{10f7}', "\u{10f7}"),
    ('\u{10f8}', "\u{10f8}"), ('\u{10f9}', "\u{10f9}"), ('\u{10fa}', "\u{10fa}"),
    ('\u{10fd}', "\u{10fd}"), ('\u{10fe}', "\u{10fe}"), ('\u{10ff}', "\u{10ff}"),
    ('\u{1f80}', "\u{1f88}"), ('\u{1f81}', "\u{1f89}"), ('\u{1f82}', "\u{1f8a}"),
    ('\u{1f83}', "\u{1f8b}"), ('\u{1f84}', "\u{1f8c}"), ('\u{1f85}', "\u{1f8d}"),
    ('\u{1f86}', "\u{1f8e}"), ('\u{1f87}', "\u{1f8f}"), ('\u{1f88}', "\u{1f88}"),
    ('\u{1f89}', "\u{1f89}"), ('\u{1f8a}', "\u{1f8a}"), ('\u{1f8b}', "\u{1f8b}"),
    ('\u{1f8c}', "\u{1f8c}"), ('\u{1f8d}', "\u{1f8d}"), ('\u{1f8e}', "\u{1f8e}"),
    ('\u{1f8f}', "\u{1f8f}"), ('\u{1f90}', "\u{1f98}"), ('\u{1f91}', "\u{1f99}"),
    ('\u{1f92}', "\u{1f9a}"), ('\u{1f93}', "\u{1f9b}"), ('\u{1f94}', "\u{1f9c}"),
    ('\u{1f95}', "\u{1f9d}"), ('\u{1f96}', "\u{1f9e}"), ('\u{1f97}', "\u{1f9f}"),
    ('\u{1f98}', "\u{1f98}"), ('\u{1f99}', "\u{1f99}"), ('\u{1f9a}', "\u{1f9a}"),
    ('\u{1f9b}', "\u{1f9b}"), ('\u{1f9c}', "\u{1f9c}"), ('\u{1f9d}', "\u{1f9d}"),
    ('\u{1f9e}', "\u{1f9e}"), ('\u{1f9f}', "\u{1f9f}"), ('\u{1fa0}', "\u{1fa8}"),
    ('\u{1fa1}', "\u{1fa9}"), ('\u{1fa2}', "\u{1faa}"), ('\u{1fa3}', "\u{1fab}"),
    ('\u{1fa4}', "\u{1fac}"), ('\u{1fa5}', "\u{1fad}"), ('\u{1fa6}', "\u{1fae}"),
    ('\u{1fa7}', "\u{1faf}"), ('\u{1fa8}', "\u{1fa8}"), ('\u{1fa9}', "\u{1fa9}"),
    ('\u{1faa}', "\u{1faa}"), ('\u{1fab}', "\u{1fab}"), ('\u{1fac}', "\u{1fac}"),
    ('\u{1fad}', "\u{1fad}"), ('\u{1fae}', "\u{1fae}"), ('\u{1faf}', "\u{1faf}"),
    ('\u{1fb2}', "\u{1fba}\u{345}"), ('\u{1fb3}', "\u{1fbc}"), ('\u{1fb4}', "\u{386}\u{345}"),
    ('\u{1fb7}', "\u{391}\u{342}\u{345}"), ('\u{1fbc}', "\u{1fbc}"),
    ('\u{1fc2}', "\u{1fca}\u{345}"), ('\u{1fc3}', "\u{1fcc}"), ('\u{1fc4}', "\u{389}\u{345}"),
    ('\u{1fc7}', "\u{397}\u{342}\u{345}"), ('\u{1fcc}', "\u{1fcc}"),
    ('\u{1ff2}', "\u{1ffa}\u{345}"), ('\u{1ff3}', "\u{1ffc}"), ('\u{1ff4}', "\u{38f}\u{345}"),
    ('\u{1ff7}', "\u{3a9}\u{342}\u{345}"), ('\u{1ffc}', "\u{1ffc}"), ('\u{fb00}', "Ff"),
    ('\u{fb01}', "Fi"), ('\u{fb02}', "Fl"), ('\u{fb03}', "Ffi"), ('\u{fb04}', "Ffl"),
    ('\u{fb05}', "St"), ('\u{fb06}', "St"), ('\u{fb13}', "\u{544}\u{576}"),
    ('\u{fb14}', "\u{544}\u{565}"), ('\u{fb15}', "\u{544}\u{56b}"), ('\u{fb16}', "\u{54e}\u{576}"),
    ('\u{fb17}', "\u{544}\u{56d}"),
];

// JSON and hashing.

/// `json.dumps(value, sort_keys=sort_keys, separators=separators)`, with the module's other
/// defaults: every character outside printable ASCII escaped (`ensure_ascii`), NaN and the
/// infinities written `NaN`, `Infinity` and `-Infinity`, floats as `repr`. Python's default
/// separators are `(", ", ": ")`; the compact ones `(",", ":")`.
pub fn json_dumps(value: &Json, sort_keys: bool, separators: (&str, &str)) -> String {
    let mut out = String::new();
    dump(value, sort_keys, separators, &mut out);
    out
}

fn dump(value: &Json, sort_keys: bool, separators: (&str, &str), out: &mut String) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Int(n) => out.push_str(&n.to_string()),
        Json::Float(x) if x.is_nan() => out.push_str("NaN"),
        Json::Float(x) if x.is_infinite() => {
            out.push_str(if *x > 0.0 { "Infinity" } else { "-Infinity" });
        }
        Json::Float(x) => out.push_str(&float_text(*x)),
        Json::Str(text) => out.push_str(&quoted(text)),
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(separators.0);
                }
                dump(item, sort_keys, separators, out);
            }
            out.push(']');
        }
        Json::Object(fields) => {
            let mut ordered: Vec<&(String, Json)> = fields.iter().collect();
            if sort_keys {
                ordered.sort_by(|a, b| a.0.cmp(&b.0));
            }
            out.push('{');
            for (index, (key, item)) in ordered.into_iter().enumerate() {
                if index > 0 {
                    out.push_str(separators.0);
                }
                out.push_str(&quoted(key));
                out.push_str(separators.1);
                dump(item, sort_keys, separators, out);
            }
            out.push('}');
        }
    }
}

/// A JSON string as `json.dumps` writes one with `ensure_ascii`.
fn quoted(text: &str) -> String {
    Json::Str(text.to_string())
        .python_dumps(false, true, true)
        .unwrap_or_default()
}

/// `hashlib.sha256(text.encode()).hexdigest()`: the SHA-256 of the UTF-8 text, in lower-case hex.
pub fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// Times.

/// A Python `datetime`: the wall clock's date and time, to the microsecond, and for an aware one its
/// UTC offset (strictly within a day of UTC, as Python's `timezone` holds it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PyDateTime {
    /// The date and time the clock shows. Python keeps microseconds; finer parts are dropped.
    pub wall: NaiveDateTime,
    /// `utcoffset()`: east of UTC is positive. `None` for a naive datetime.
    pub offset: Option<TimeDelta>,
}

impl PyDateTime {
    /// An instant as an aware datetime in UTC, as `at.astimezone(timezone.utc)` holds it.
    pub fn from_utc(at: chrono::DateTime<Utc>) -> PyDateTime {
        PyDateTime {
            wall: at.naive_utc(),
            offset: Some(TimeDelta::zero()),
        }
    }

    /// The instant: `self.astimezone(timezone.utc)` for an aware datetime, and a naive one read as
    /// UTC, as the card reads one. `None` outside Python's years 1 to 9999 (`OverflowError`).
    pub fn utc(&self) -> Option<chrono::DateTime<Utc>> {
        let instant = match self.offset {
            Some(offset) => self.wall.checked_sub_signed(offset)?,
            None => self.wall,
        };
        (1..=9999)
            .contains(&instant.year())
            .then(|| instant.and_utc())
    }
}

/// `at.isoformat()`: `YYYY-MM-DDTHH:MM:SS`, then `.ffffff` when the microseconds are not zero, then
/// for an aware datetime its offset as `+HH:MM` (with `:SS` and `.ffffff` when it has them).
pub fn isoformat(at: &PyDateTime) -> String {
    let wall = at.wall;
    let mut out = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        wall.year(),
        wall.month(),
        wall.day(),
        wall.hour(),
        wall.minute(),
        wall.second()
    );
    let micros = wall.nanosecond() % 1_000_000_000 / 1000;
    if micros != 0 {
        out.push_str(&format!(".{micros:06}"));
    }
    if let Some(offset) = at.offset {
        out.push_str(&offset_text(offset));
    }
    out
}

/// Python's `_format_offset`: `+HH:MM`, and `:SS`, `.ffffff` when the offset has them.
fn offset_text(offset: TimeDelta) -> String {
    let sign = if offset < TimeDelta::zero() { '-' } else { '+' };
    let micros = offset.num_microseconds().unwrap_or(0).unsigned_abs();
    let seconds = micros / 1_000_000;
    let fraction = micros % 1_000_000;
    let mut out = format!("{sign}{:02}:{:02}", seconds / 3600, seconds / 60 % 60);
    if !seconds.is_multiple_of(60) || fraction != 0 {
        out.push_str(&format!(":{:02}", seconds % 60));
        if fraction != 0 {
            out.push_str(&format!(".{fraction:06}"));
        }
    }
    out
}

/// `wall.strftime(format)` in the C locale, as glibc writes it, for the directives the card uses:
/// `%Y` (the year's digits, unpadded), `%m`, `%d`, `%H`, `%I`, `%M` and `%S` (two digits, or none
/// padded with `%-`), `%p` (`AM` or `PM`), `%b` (`Jan` to `Dec`) and `%%`. `None` for any other
/// directive, which this does not reproduce.
pub fn strftime(wall: NaiveDateTime, format: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut out = String::new();
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut directive = chars.next()?;
        let unpadded = directive == '-';
        if unpadded {
            directive = chars.next()?;
        }
        let hour12 = match wall.hour() % 12 {
            0 => 12,
            hour => hour,
        };
        let number = match directive {
            'm' => wall.month(),
            'd' => wall.day(),
            'H' => wall.hour(),
            'I' => hour12,
            'M' => wall.minute(),
            'S' => wall.second(),
            _ => {
                match (directive, unpadded) {
                    ('Y', false) => out.push_str(&wall.year().to_string()),
                    ('p', false) => out.push_str(if wall.hour() < 12 { "AM" } else { "PM" }),
                    ('b', false) => out.push_str(MONTHS.get(wall.month0() as usize)?),
                    ('%', false) => out.push('%'),
                    _ => return None,
                }
                continue;
            }
        };
        if unpadded {
            out.push_str(&number.to_string());
        } else {
            out.push_str(&format!("{number:02}"));
        }
    }
    Some(out)
}

/// `datetime.fromisoformat(text)`, as CPython 3.12's C code reads it, oddities included: a date
/// (`2026-03-09`, `20260309`, `2026-W11-1`, `2026W111`), then optionally any one character and a
/// time (`HH[:MM[:SS[.f]]]`, or without colons; the fraction after `.` or `,`, cut to six digits),
/// then optionally `Z` or an offset written as a time (`+05:30`, `-0800`, `+05`). An offset of zero
/// seconds is UTC whatever its microseconds. `None` where Python raises `ValueError`.
// Cannot overflow: the separator is at most 10 bytes in, and a character at most 4 bytes wide.
#[allow(clippy::arithmetic_side_effects)]
pub fn fromisoformat(text: &str) -> Option<PyDateTime> {
    if text.chars().count() < 7 {
        return None;
    }
    let bytes = text.as_bytes();
    let separator = date_end(bytes)?;
    let date = iso_date(bytes, separator)?;
    let mut clock = [0u32; 4];
    let mut offset = None;
    if bytes.len() > separator {
        // The separator may be any character; CPython steps over its UTF-8 bytes by the first.
        let lead = byte_at(bytes, separator);
        let width = if lead & 0x80 == 0 {
            1
        } else {
            match lead & 0xf0 {
                0xe0 => 3,
                0xf0 => 4,
                _ => 2,
            }
        };
        (clock, offset) = iso_time(bytes, separator + width)?;
    }
    let [hour, minute, second, micro] = clock;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let time = NaiveTime::from_hms_micro_opt(hour, minute, second, micro)?;
    let offset = match offset {
        None => None,
        Some(micros) if micros.unsigned_abs() < 86_400_000_000 => {
            Some(TimeDelta::microseconds(micros))
        }
        Some(_) => return None,
    };
    Some(PyDateTime {
        wall: NaiveDateTime::new(date, time),
        offset,
    })
}

/// The byte at `index`, or 0 past the end, as C reads its terminator.
fn byte_at(bytes: &[u8], index: usize) -> u8 {
    bytes.get(index).copied().unwrap_or(0)
}

/// Exactly `count` ASCII digits from `start` as a number, or `None`.
// Cannot overflow: callers read at most 6 digits, so `value` stays below 10^6, from a `start`
// within the text or a few bytes past it.
#[allow(clippy::arithmetic_side_effects)]
fn iso_digits(bytes: &[u8], start: usize, count: usize) -> Option<u32> {
    let mut value = 0u32;
    for index in start..start + count {
        let byte = byte_at(bytes, index);
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
    }
    Some(value)
}

/// `_find_isoformat_datetime_separator`: where the date ends, judged from its shape.
// Cannot overflow: `index` is raised only while below the text's length.
#[allow(clippy::arithmetic_side_effects)]
fn date_end(bytes: &[u8]) -> Option<usize> {
    let length = bytes.len();
    if length == 7 {
        return Some(7);
    }
    let at = |index| byte_at(bytes, index);
    if at(4) == b'-' {
        if at(5) != b'W' {
            return Some(10);
        }
        if length > 8 && at(8) == b'-' {
            if length == 9 {
                return None;
            }
            if length > 10 && at(10).is_ascii_digit() {
                return Some(8);
            }
            return Some(10);
        }
        return Some(8);
    }
    if at(4) == b'W' {
        let mut index = 7;
        while index < length && at(index).is_ascii_digit() {
            index += 1;
        }
        if index < 9 {
            return Some(index);
        }
        return Some(if index % 2 == 0 { 7 } else { 8 });
    }
    Some(8)
}

/// `parse_isoformat_date` over the date's first `length` bytes, and the date it names.
// Cannot overflow: `place` starts at 4 or 5 and moves at most 4 bytes on.
#[allow(clippy::arithmetic_side_effects)]
fn iso_date(bytes: &[u8], length: usize) -> Option<NaiveDate> {
    let at = |index| byte_at(bytes, index);
    let year = iso_digits(bytes, 0, 4)?;
    let dashed = at(4) == b'-';
    let mut place = if dashed { 5 } else { 4 };
    let year = i32::try_from(year).ok()?;
    if at(place) == b'W' {
        place += 1;
        let week = iso_digits(bytes, place, 2)?;
        place += 2;
        let mut day = 1;
        if place < length {
            if dashed {
                if at(place) != b'-' {
                    return None;
                }
                place += 1;
            }
            day = iso_digits(bytes, place, 1)?;
        }
        if !(1..=9999).contains(&year) {
            return None;
        }
        let weekday = match day {
            1 => chrono::Weekday::Mon,
            2 => chrono::Weekday::Tue,
            3 => chrono::Weekday::Wed,
            4 => chrono::Weekday::Thu,
            5 => chrono::Weekday::Fri,
            6 => chrono::Weekday::Sat,
            7 => chrono::Weekday::Sun,
            _ => return None,
        };
        let date = NaiveDate::from_isoywd_opt(year, week, weekday)?;
        return (1..=9999).contains(&date.year()).then_some(date);
    }
    let month = iso_digits(bytes, place, 2)?;
    place += 2;
    if dashed {
        if at(place) != b'-' {
            return None;
        }
        place += 1;
    }
    let day = iso_digits(bytes, place, 2)?;
    if !(1..=9999).contains(&year) {
        return None;
    }
    NaiveDate::from_ymd_opt(year, month, day)
}

/// `parse_isoformat_time` from `start` to the end: the hours, minutes, seconds and microseconds,
/// and the offset in microseconds for an aware time.
// Cannot overflow: `zone` stays within the text or a few bytes past it; the offset's hours,
// minutes and seconds are two digits each, and its microseconds below 10^6.
#[allow(clippy::arithmetic_side_effects)]
fn iso_time(bytes: &[u8], start: usize) -> Option<([u32; 4], Option<i64>)> {
    let end = bytes.len();
    // The offset starts at the first `Z`, `+` or `-`; the end when there is none.
    let mut zone = start;
    loop {
        if matches!(byte_at(bytes, zone), b'Z' | b'+' | b'-') {
            break;
        }
        zone += 1;
        if zone >= end {
            break;
        }
    }
    let (clock, more) = hh_mm_ss_ff(bytes, start, zone)?;
    if zone == end {
        return (!more).then_some((clock, None));
    }
    let marker = byte_at(bytes, zone);
    if marker == b'Z' {
        return (byte_at(bytes, zone + 1) == 0).then_some((clock, Some(0)));
    }
    let sign: i64 = if marker == b'-' { -1 } else { 1 };
    let ([hours, minutes, seconds, micros], more) = hh_mm_ss_ff(bytes, zone + 1, end)?;
    if more {
        return None;
    }
    let seconds = sign * (i64::from(hours) * 3600 + i64::from(minutes) * 60 + i64::from(seconds));
    let total = if seconds == 0 {
        0
    } else {
        seconds * 1_000_000 + sign * i64::from(micros)
    };
    Some((clock, Some(total)))
}

/// `parse_hh_mm_ss_ff` over `start..end`: `HH[:?MM[:?SS]]` and a fraction, and whether anything
/// follows (C's return value 1, which only an offset after it makes good).
// Cannot overflow: `place` moves a few bytes at a time and stays within the text or a few bytes
// past it; `micro` is below 10^count and `scale` 10^(6 - count).
#[allow(clippy::arithmetic_side_effects)]
fn hh_mm_ss_ff(bytes: &[u8], start: usize, end: usize) -> Option<([u32; 4], bool)> {
    const CORRECTION: [u32; 5] = [100_000, 10_000, 1000, 100, 10];
    let mut clock = [0u32; 4];
    let mut place = start;
    let mut colons = true;
    for index in 0..3 {
        let value = iso_digits(bytes, place, 2)?;
        if let Some(slot) = clock.get_mut(index) {
            *slot = value;
        }
        place += 2;
        let next = byte_at(bytes, place);
        place += 1;
        if index == 0 {
            colons = next == b':';
        }
        if place >= end {
            return Some((clock, next != 0));
        } else if colons && next == b':' {
            continue;
        } else if next == b'.' || next == b',' {
            break;
        } else if !colons {
            place -= 1;
        } else {
            return None;
        }
    }
    let count = end.saturating_sub(place).min(6);
    let mut micro = iso_digits(bytes, place, count)?;
    if let Some(scale) = count.checked_sub(1).and_then(|index| CORRECTION.get(index)) {
        micro *= scale;
    }
    place += count;
    while byte_at(bytes, place).is_ascii_digit() {
        place += 1;
    }
    if let Some(slot) = clock.get_mut(3) {
        *slot = micro;
    }
    Some((clock, byte_at(bytes, place) != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_answers_up_to_pythons_largest_precision() {
        // Recording this precision would have Python reserve 2 GB, so `general/huge-precision-tiny`
        // records 10^8, which answers the same: past the float's digits, precision adds only zeros.
        let tiny = general(1e-300, 100_000_000);
        assert_eq!(tiny.as_deref().map(str::len), Some(756));
        assert_eq!(general(1e-300, LARGEST_PRECISION), tiny);
        assert_eq!(
            general(-1e300, LARGEST_PRECISION).map(|text| text.len()),
            Some(302)
        );
        assert_eq!(general(1e-300, LARGEST_PRECISION + 1), None);
        assert_eq!(general(1e-300, usize::MAX), None);
    }

    #[test]
    fn padding_stops_at_two_to_the_twentieth() {
        // Past 65,535 places, where `format!`'s own padding panics, as Python writes them.
        let wide = format!("1.5{}", "0".repeat(65_535));
        assert_eq!(fixed(1.5, 65_536).as_deref(), Some(wide.as_str()));
        // Python writes these texts, megabytes long; the port refuses them.
        let places = fixed(1.5, LONGEST_PADDING);
        assert_eq!(places.as_deref().map(str::len), Some(LONGEST_PADDING + 2));
        assert_eq!(fixed(1.5, LONGEST_PADDING + 1), None);
        assert_eq!(fixed_grouped(-1234.5, LONGEST_PADDING + 1), None);
        assert_eq!(fixed(1.5, usize::MAX), None);
        // `nan` and `inf` are short at any number of places Python takes.
        assert_eq!(fixed(f64::NAN, LONGEST_PADDING + 1).as_deref(), Some("nan"));
        assert_eq!(
            fixed(f64::INFINITY, LARGEST_PRECISION).as_deref(),
            Some("inf")
        );
        assert_eq!(fixed(f64::NAN, LARGEST_PRECISION + 1), None);
        let padded = ljust("ab", LONGEST_PADDING + 2);
        assert_eq!(padded.as_deref().map(str::len), Some(LONGEST_PADDING + 2));
        assert_eq!(ljust("ab", LONGEST_PADDING + 3), None);
        assert_eq!(rjust("ab", LONGEST_PADDING + 3), None);
        assert_eq!(rjust("ab", usize::MAX), None);
        // A text longer than the width needs no padding, whatever the width.
        assert_eq!(ljust("abcdef", 3).as_deref(), Some("abcdef"));
    }

    #[test]
    fn newer_case_was_made_for_this_unicode() {
        // `NEWER_CASE` compares Python 3.12's Unicode 15.0.0 with Rust's 17.0.0. A toolchain with
        // other Unicode tables maps other characters: compare `str.lower`, `str.upper` and
        // `str.capitalize` of every code point again, remake the list, then change this version.
        assert_eq!(char::UNICODE_VERSION, (17, 0, 0));
    }
}
