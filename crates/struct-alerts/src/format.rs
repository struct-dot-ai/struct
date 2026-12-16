//! Numbers, units, times and durations as an alert card writes them.
//!
//! - A number keeps three significant figures, with thousands separators, and a whole number below
//!   10^15 is written exactly: `1,240`, `5.8`, `0.0123`, and `7,410` for 7412.5.
//! - Units follow the condition language's list: `%` sticks to the number, a ratio (`1`) reads as a
//!   percentage, times scale to the largest unit that keeps the number at 1 or more (`7.4 s`,
//!   `412 ms`), bytes to KB, MB and GB, `USD` as dollars, and counts per second as `/s`. Any other
//!   unit is the author's text, escaped and written after the number.
//! - Times are Slack date tokens, so each reader sees their own time zone; the fallback text is UTC.
//!
//! Every function writes what the Python function of the same name writes, byte for byte, with
//! Python's rounding ([`py`]): the float's exact binary value rounded half to even. Where Python
//! raises, the function returns `None`.

use chrono::{DateTime, Timelike, Utc};

use crate::{mrkdwn, py};

/// A no-break space: `since 3:15 PM` stays on one line.
pub const NBSP: &str = "\u{a0}";

/// Time units from the largest down; a time is written in the first that keeps it at 1 or more.
const TIME_UNITS: [(&str, f64); 6] = [
    ("h", 3600.0),
    ("min", 60.0),
    ("s", 1.0),
    ("ms", 1e-3),
    ("\u{b5}s", 1e-6),
    ("ns", 1e-9),
];

/// Byte units from the largest down, as [`TIME_UNITS`].
const BYTE_UNITS: [(&str, f64); 4] = [
    ("GB", 1024.0 * 1024.0 * 1024.0),
    ("MB", 1024.0 * 1024.0),
    ("KB", 1024.0),
    ("B", 1.0),
];

/// Seconds in one of the condition language's time units.
fn time_factor(unit: &str) -> Option<f64> {
    match unit {
        "ns" => Some(1e-9),
        "us" => Some(1e-6),
        "ms" => Some(1e-3),
        "s" => Some(1.0),
        "min" => Some(60.0),
        "h" => Some(3600.0),
        _ => None,
    }
}

/// Bytes in one of the condition language's byte units.
fn byte_factor(unit: &str) -> Option<f64> {
    match unit {
        "By" => Some(1.0),
        "KiBy" => Some(1024.0),
        "MiBy" => Some(1024.0 * 1024.0),
        "GiBy" => Some(1024.0 * 1024.0 * 1024.0),
        _ => None,
    }
}

/// `value` at three significant figures with thousands separators, and a whole number below 10^15
/// exactly; `n/a` when it is not finite. `None` from about 1.795e308 up, where rounding to three
/// figures overflows and Python raises `OverflowError`.
pub fn number(value: f64) -> Option<String> {
    if !value.is_finite() {
        return Some("n/a".to_string());
    }
    if value == value.trunc() && value.abs() < 1e15 {
        return py::int_grouped(value);
    }
    // Python takes the magnitude from the C library's log10, as this does.
    let magnitude = value.abs().log10().floor() as i32;
    // Cannot overflow: a finite float that is not 0 has its log10's floor within -324..=308.
    #[allow(clippy::arithmetic_side_effects)]
    let decimals = 2 - magnitude; // negative from 1,000 up: 7412.5 reads 7,410
    let rounded = py::round(value, decimals)?;
    if decimals <= 0 {
        return py::int_grouped(rounded);
    }
    let text = py::fixed_grouped(rounded, decimals.unsigned_abs() as usize)?;
    Some(text.trim_end_matches('0').trim_end_matches('.').to_string())
}

/// `value` in `unit` as a person reads it (see the module docs); `no value` when there is none or
/// it is not finite. `None` where [`number`] is `None`.
pub fn with_unit(value: Option<f64>, unit: Option<&str>) -> Option<String> {
    let Some(value) = value.filter(|value| value.is_finite()) else {
        return Some("no value".to_string());
    };
    // Python takes one `/s` off a unit it doesn't know and writes the rest again, so this loops: a
    // unit of more `/s` than Python's recursion limit allows is written here, where Python raises.
    let mut unit = unit.unwrap_or("");
    let mut per_second = String::new();
    loop {
        if let Some(text) = known_unit(value, unit) {
            return Some(format!("{}{per_second}", text?));
        }
        let Some(rest) = unit.strip_suffix("/s") else {
            break;
        };
        unit = rest;
        per_second.push_str("/s");
    }
    // Any other unit is the author's text: escaped, so `<!channel>` can't mention anyone.
    let name = mrkdwn::escape(unit.trim_matches(|c| c == '{' || c == '}'));
    Some(format!("{} {name}{per_second}", number(value)?))
}

/// What [`with_unit`] writes for a unit it knows (`None` inside where [`number`] is), or `None`
/// for a unit it doesn't.
fn known_unit(value: f64, unit: &str) -> Option<Option<String>> {
    let text = match unit {
        "" | "{count}" => number(value),
        "%" => number(value).map(|text| format!("{text}%")),
        "1" => number(value * 100.0).map(|text| format!("{text}%")),
        "USD" if value < 0.0 => py::fixed_grouped(value.abs(), 2).map(|text| format!("-${text}")),
        "USD" => py::fixed_grouped(value, 2).map(|text| format!("${text}")),
        "{count}/s" => number(value).map(|text| format!("{text}/s")),
        "{count}/min" => number(value).map(|text| format!("{text}/min")),
        _ => match time_factor(unit) {
            Some(factor) => scaled(value * factor, &TIME_UNITS),
            None => scaled(value * byte_factor(unit)?, &BYTE_UNITS),
        },
    };
    Some(text)
}

/// `amount` in the first of `units` it is at least 1 of, else in the last.
fn scaled(amount: f64, units: &[(&str, f64)]) -> Option<String> {
    let (name, factor) = units
        .iter()
        .find(|(_, factor)| amount.abs() >= *factor)
        .or(units.last())?;
    Some(format!("{} {name}", number(amount / factor)?))
}

/// A time of day as a Slack date token: `3:15 PM` in the reader's own zone, UTC in the fallback.
pub fn clock(at: DateTime<Utc>) -> String {
    format!(
        "<!date^{}^{{time}}|{} UTC>",
        unix_seconds(at),
        clock_text(at)
    )
}

/// What a reader sees of [`clock`] (`3:15 PM`, in their own zone), for measuring a line.
pub fn clock_text(at: DateTime<Utc>) -> String {
    let hour = at.hour();
    let half = if hour < 12 { "AM" } else { "PM" };
    let hour = match hour % 12 {
        0 => 12,
        other => other,
    };
    format!("{hour}:{:02} {half}", at.minute())
}

/// `int(at.timestamp())` in Python: the exact seconds rounded once to the nearest float, then cut
/// toward zero. That is the whole seconds for any year to 2242; later, a time within a microsecond
/// of the next second can round up to it, as Python's does.
pub(crate) fn unix_seconds(at: DateTime<Utc>) -> i64 {
    let micros = at.timestamp_micros();
    match format!("{micros}e-6").parse::<f64>() {
        Ok(seconds) => seconds.trunc() as i64,
        Err(_) => micros / 1_000_000,
    }
}

/// `47 min`, `2 h 5 min`, `3 d 4 h`: at most two parts, and no seconds past a minute; `0 s` below
/// zero. `None` for NaN and the infinities, which Python's `int()` refuses.
pub fn duration(seconds: f64) -> Option<String> {
    if !seconds.is_finite() {
        return None;
    }
    // Python's int() keeps every digit of the whole seconds, so this divides their decimal digits.
    let whole = seconds.trunc();
    let s = if whole > 0.0 {
        format!("{whole:.0}")
    } else {
        "0".to_string()
    };
    let (minutes, _) = divide(&s, 60);
    if minutes == "0" {
        return Some(format!("{s} s"));
    }
    let (hours, minute) = divide(&minutes, 60);
    if hours == "0" {
        return Some(format!("{minutes} min"));
    }
    let (days, hour) = divide(&hours, 24);
    if days == "0" {
        let minute = if minute > 0 {
            format!(" {minute} min")
        } else {
            String::new()
        };
        return Some(format!("{hours} h{minute}"));
    }
    let hour = if hour > 0 {
        format!(" {hour} h")
    } else {
        String::new()
    };
    Some(format!("{days} d{hour}"))
}

/// A check's window: `last 15 min`, `last 1 h`, `last 2 d`, or `last 90 s`.
pub fn window(seconds: i64) -> String {
    if seconds % 86400 == 0 && seconds >= 86400 {
        return format!("last {} d", seconds / 86400);
    }
    if seconds % 3600 == 0 && seconds >= 3600 {
        return format!("last {} h", seconds / 3600);
    }
    if seconds % 60 == 0 {
        return format!("last {} min", seconds / 60);
    }
    format!("last {seconds} s")
}

/// A whole number's decimal digits divided by `divisor`: the quotient's digits (`0` for zero) and
/// the remainder.
// Cannot overflow: the callers divide by 60 or 24, and the remainder stays below the divisor, so
// `current` stays below 600.
#[allow(clippy::arithmetic_side_effects)]
fn divide(digits: &str, divisor: u32) -> (String, u32) {
    let mut quotient = String::with_capacity(digits.len());
    let mut remainder: u64 = 0;
    for digit in digits.chars().filter_map(|c| c.to_digit(10)) {
        let current = remainder * 10 + u64::from(digit);
        let next = current / u64::from(divisor);
        remainder = current % u64::from(divisor);
        if !(quotient.is_empty() && next == 0) {
            quotient.push(char::from_digit(next as u32, 10).unwrap_or('0'));
        }
    }
    if quotient.is_empty() {
        quotient.push('0');
    }
    (quotient, remainder as u32)
}
