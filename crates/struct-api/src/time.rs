//! Time: the clock the server reads, and datetimes written and read as the hosted API does.
//!
//! Answers write a UTC time as `2026-12-03T02:05:05Z`, with six digits of microseconds only when
//! there are any (`2026-12-03T02:05:05.120000Z`). Requests may give a datetime as ISO 8601 text
//! (`2027-01-31`, `2027-01-31T09:00`, `2027-01-31 09:00:00.5+02:00`), or as Unix seconds; text
//! without an offset is UTC.

use std::sync::Mutex;

use chrono::{
    DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, SubsecRound, TimeZone, Utc,
};
use serde::Serializer;
use serde_json::Number;

/// Where the server reads the time. Tests use [`FixedClock`].
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> DateTime<Utc>;
}

/// The system clock, to the microsecond, as the stores keep times.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now().trunc_subsecs(6)
    }
}

/// A clock that reads a set time, for tests.
#[derive(Debug)]
pub struct FixedClock(Mutex<DateTime<Utc>>);

impl FixedClock {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self(Mutex::new(now))
    }

    pub fn set(&self, now: DateTime<Utc>) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = now;
    }

    pub fn advance(&self, by: Duration) {
        let mut now = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *now += by;
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A UTC time as the hosted API writes it.
pub fn format_datetime(at: &DateTime<Utc>) -> String {
    let micros = at.timestamp_subsec_micros();
    if micros == 0 {
        at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        format!("{}.{micros:06}Z", at.format("%Y-%m-%dT%H:%M:%S"))
    }
}

/// `serialize_with` for a UTC time.
pub fn serialize_datetime<S: Serializer>(
    at: &DateTime<Utc>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_datetime(at))
}

/// `serialize_with` for an optional UTC time; `None` is `null`.
pub fn serialize_optional_datetime<S: Serializer>(
    at: &Option<DateTime<Utc>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match at {
        Some(at) => serialize_datetime(at, serializer),
        None => serializer.serialize_none(),
    }
}

/// Why text is not a datetime, in the words the hosted API uses after "Input should be a valid
/// datetime or date, ". When text is neither a datetime nor a date, the reason given is why it is
/// not a date.
pub fn parse_datetime_text(text: &str) -> Result<DateTime<Utc>, &'static str> {
    // Text that is a number, such as "4070908800" or "4070908800.5", is Unix time, as a number is.
    if is_number_text(text) {
        if let Some(whole) = whole_unix_time(text) {
            return whole;
        }
        if let Some(at) = text.parse::<f64>().ok().and_then(datetime_from_number) {
            return in_years_held(at);
        }
    }
    let at = match parse_datetime(text.as_bytes()) {
        Some(at) => at,
        None => {
            let date = parse_date_prefix(text.as_bytes())?;
            if text.len() > 10 {
                return Err("unexpected extra characters at the end of the input");
            }
            Utc.from_utc_datetime(&date.and_time(NaiveTime::MIN))
        }
    };
    // The year as written counts, whatever year its offset makes it in UTC.
    if text.starts_with("0000") {
        return Err(IN_YEAR_0);
    }
    Ok(at)
}

/// Unix time in the years 1 to 9999, which Python's `datetime` holds, or the hosted API's refusal.
fn in_years_held(at: DateTime<Utc>) -> Result<DateTime<Utc>, &'static str> {
    match at.year() {
        1..=9999 => Ok(at),
        0 => Err(IN_YEAR_0),
        ..0 => Err(BEFORE_YEAR_0),
        _ => Err(AFTER_YEAR_9999),
    }
}

/// A JSON number given for a datetime, or why the hosted API refuses it: a whole number of
/// milliseconds exactly, any other number as [`datetime_from_number`] reads it.
pub fn unix_time(number: &Number) -> Result<DateTime<Utc>, &'static str> {
    if let Some(whole) = number.as_i64().and_then(whole_milliseconds) {
        return whole;
    }
    let number = number.as_f64().unwrap_or(f64::INFINITY);
    match datetime_from_number(number) {
        Some(at) => in_years_held(at),
        None if number < 0.0 => Err(BEFORE_YEAR_0),
        None => Err(AFTER_YEAR_9999),
    }
}

/// The hosted API's refusal of whole-number Unix time before the year 0.
pub const BEFORE_YEAR_0: &str = "dates before 0000 are not supported as unix timestamps";
/// The hosted API's refusal of whole-number Unix time in the year 0, which Python's `datetime`
/// doesn't hold: a `datetime_parsing` error, where the others are `datetime_from_date_parsing`.
pub const IN_YEAR_0: &str = "year 0 is out of range";
/// The hosted API's refusal of whole-number Unix time after the year 9999.
pub const AFTER_YEAR_9999: &str = "dates after 9999 are not supported as unix timestamps";

/// Whole-number Unix time text in milliseconds, as the hosted API reads it: exactly, or refused
/// outside the years Python's `datetime` holds. None for anything else, which reads as before:
/// digits within 2e10 are seconds (a float holds them exactly), longer ones than a signed 64-bit
/// number are read as a date, and text with a fraction reads as a float.
fn whole_unix_time(text: &str) -> Option<Result<DateTime<Utc>, &'static str>> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let magnitude: i64 = digits.parse().ok()?;
    whole_milliseconds(if negative { -magnitude } else { magnitude })
}

/// A whole number large enough to be milliseconds, read exactly or refused; None for seconds.
fn whole_milliseconds(millis: i64) -> Option<Result<DateTime<Utc>, &'static str>> {
    if millis.unsigned_abs() <= 20_000_000_000 {
        return None;
    }
    if millis < -62_167_219_200_000 {
        return Some(Err(BEFORE_YEAR_0));
    }
    if millis < -62_135_596_800_000 {
        return Some(Err(IN_YEAR_0));
    }
    if millis > 253_402_300_799_999 {
        return Some(Err(AFTER_YEAR_9999));
    }
    let nanos = u32::try_from(millis.rem_euclid(1000) * 1_000_000).ok()?;
    DateTime::from_timestamp(millis.div_euclid(1000), nanos).map(Ok)
}

/// Unix seconds as a time, or milliseconds when the number is too large to be seconds, as the
/// hosted API reads a number given for a datetime.
pub fn datetime_from_number(number: f64) -> Option<DateTime<Utc>> {
    if !number.is_finite() {
        return None;
    }
    let seconds = if number.abs() > 2e10 {
        number / 1000.0
    } else {
        number
    };
    let whole = seconds.floor();
    let micros = ((seconds - whole) * 1_000_000.0).round() as i64;
    DateTime::from_timestamp(whole as i64, 0).map(|at| at + Duration::microseconds(micros))
}

/// Digits, with an optional minus sign and an optional fraction, and nothing else (no spaces).
fn is_number_text(text: &str) -> bool {
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    !whole.is_empty()
        && !fraction.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit())
        && fraction.bytes().all(|b| b.is_ascii_digit())
}

fn digits(bytes: &[u8]) -> Option<u32> {
    bytes.iter().try_fold(0u32, |value, byte| {
        byte.is_ascii_digit()
            .then(|| value * 10 + u32::from(byte - b'0'))
    })
}

/// The date at the start of the text, checked in the order the hosted API checks it.
fn parse_date_prefix(bytes: &[u8]) -> Result<NaiveDate, &'static str> {
    if bytes.len() < 10 {
        return Err("input is too short");
    }
    let year = digits(&bytes[0..4]).ok_or("invalid character in year")?;
    if bytes[4] != b'-' {
        return Err("invalid date separator, expected `-`");
    }
    let month = digits(&bytes[5..7]).ok_or("invalid character in month")?;
    if bytes[7] != b'-' {
        return Err("invalid date separator, expected `-`");
    }
    let day = digits(&bytes[8..10]).ok_or("invalid character in day")?;
    if !(1..=12).contains(&month) {
        return Err("month value is outside expected range of 1-12");
    }
    NaiveDate::from_ymd_opt(year as i32, month, day).ok_or("day value is outside expected range")
}

/// `YYYY-MM-DD` then `T`, `t`, `_` or a space, `HH:MM`, optional `:SS` and a fraction, then an
/// optional `Z` or `±HH[:MM]`. Digits of the fraction past the sixth are dropped, as the hosted API
/// truncates them. Without an offset the time is UTC.
fn parse_datetime(bytes: &[u8]) -> Option<DateTime<Utc>> {
    let date = parse_date_prefix(bytes).ok()?;
    let rest = bytes.get(10..)?;
    let (&separator, rest) = rest.split_first()?;
    if !matches!(separator, b'T' | b't' | b'_' | b' ') || rest.len() < 5 || rest[2] != b':' {
        return None;
    }
    let hour = digits(&rest[0..2])?;
    let minute = digits(&rest[3..5])?;
    let mut rest = &rest[5..];
    let mut second = 0;
    let mut micros = 0;
    if rest.first() == Some(&b':') {
        second = digits(rest.get(1..3)?)?;
        rest = &rest[3..];
        if rest.first() == Some(&b'.') {
            let fraction: &[u8] = &rest[1..];
            let length = fraction
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if length == 0 {
                return None;
            }
            let kept = length.min(6);
            micros = digits(&fraction[..kept])? * 10u32.pow(6 - kept as u32);
            rest = &fraction[length..];
        }
    }
    let time = NaiveTime::from_hms_micro_opt(hour, minute, second, micros)?;
    let naive = NaiveDateTime::new(date, time);
    let offset_seconds: i64 = match rest {
        [] | [b'Z'] | [b'z'] => 0,
        [sign @ (b'+' | b'-'), offset @ ..] => {
            let (hours, minutes) = match offset {
                [h1, h2] => (digits(&[*h1, *h2])?, 0),
                [h1, h2, m1, m2] => (digits(&[*h1, *h2])?, digits(&[*m1, *m2])?),
                [h1, h2, b':', m1, m2] => (digits(&[*h1, *h2])?, digits(&[*m1, *m2])?),
                _ => return None,
            };
            if hours >= 24 || minutes >= 60 {
                return None;
            }
            let seconds = i64::from(hours * 3600 + minutes * 60);
            if *sign == b'-' {
                -seconds
            } else {
                seconds
            }
        }
        _ => return None,
    };
    Some(Utc.from_utc_datetime(&(naive - Duration::seconds(offset_seconds))))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn writes_microseconds_only_when_there_are_any() {
        assert_eq!(
            format_datetime(&at("2026-11-05T01:02:03Z")),
            "2026-11-05T01:02:03Z"
        );
        assert_eq!(
            format_datetime(&at("2026-11-05T01:02:03.12Z")),
            "2026-11-05T01:02:03.120000Z"
        );
        assert_eq!(
            format_datetime(&at("2026-11-05T01:02:03.000007Z")),
            "2026-11-05T01:02:03.000007Z"
        );
    }

    #[test]
    fn reads_the_forms_the_hosted_api_reads() {
        assert_eq!(
            parse_datetime_text("2099-01-01"),
            Ok(at("2099-01-01T00:00:00Z"))
        );
        assert_eq!(
            parse_datetime_text("2099-01-01 00:00"),
            Ok(at("2099-01-01T00:00:00Z"))
        );
        assert_eq!(
            parse_datetime_text("2099-01-01T09:30:15.5+02:00"),
            Ok(at("2099-01-01T07:30:15.5Z"))
        );
        assert_eq!(
            parse_datetime_text("2099-01-01T09:30:15-0130"),
            Ok(at("2099-01-01T11:00:15Z"))
        );
        assert_eq!(
            parse_datetime_text("2099-01-01t09:30z"),
            Ok(at("2099-01-01T09:30:00Z"))
        );
        assert_eq!(
            datetime_from_number(4_070_908_800.0),
            Some(at("2099-01-01T00:00:00Z"))
        );
        assert_eq!(
            datetime_from_number(4_070_908_800_000.0),
            Some(at("2099-01-01T00:00:00Z"))
        );
    }

    #[test]
    fn reads_number_text_as_unix_time_and_truncates_long_fractions() {
        assert_eq!(
            parse_datetime_text("4070908800"),
            Ok(at("2099-01-01T00:00:00Z"))
        );
        assert_eq!(
            parse_datetime_text("4070908800.5"),
            Ok(at("2099-01-01T00:00:00.5Z"))
        );
        assert_eq!(
            parse_datetime_text("40709088000000"),
            Ok(at("3260-01-08T00:00:00Z"))
        );
        assert_eq!(
            parse_datetime_text("2099-01-01T00:00:00.1234567Z"),
            Ok(at("2099-01-01T00:00:00.123456Z"))
        );
        // A number with a space around it is not a number: the date check reports it.
        assert_eq!(
            parse_datetime_text(" 4070908800"),
            Err("invalid character in year")
        );
    }

    #[test]
    fn says_why_text_is_not_a_date_as_the_hosted_api_does() {
        assert_eq!(parse_datetime_text("nope"), Err("input is too short"));
        assert_eq!(parse_datetime_text(""), Err("input is too short"));
        assert_eq!(
            parse_datetime_text("2099-13-01T00:00:00Z"),
            Err("month value is outside expected range of 1-12")
        );
        assert_eq!(
            parse_datetime_text("2099-02-30"),
            Err("day value is outside expected range")
        );
        assert_eq!(
            parse_datetime_text("20x9-01-01"),
            Err("invalid character in year")
        );
        assert_eq!(
            parse_datetime_text("2099/01/01"),
            Err("invalid date separator, expected `-`")
        );
        assert_eq!(
            parse_datetime_text("2099-01-01T25:00:00Z"),
            Err("unexpected extra characters at the end of the input")
        );
    }

    #[test]
    fn whole_unix_milliseconds_are_read_exactly_or_refused_as_the_hosted_api_reads_them() {
        // Each answer is pydantic's for the same text (AwareDatetime, lax).
        for (text, expected) in [
            ("-8334601228800000", Err(BEFORE_YEAR_0)),
            ("-62167219200001", Err(BEFORE_YEAR_0)),
            ("-62167219200000", Err(IN_YEAR_0)),
            ("-62135596800001", Err(IN_YEAR_0)),
            ("253402300800000", Err(AFTER_YEAR_9999)),
            ("0253402300800000", Err(AFTER_YEAR_9999)),
            ("9223372036854775807", Err(AFTER_YEAR_9999)),
            ("-62135596800000", Ok("0001-01-01T00:00:00Z")),
            ("253402300799999", Ok("9999-12-31T23:59:59.999Z")),
            ("-20000000000", Ok("1336-03-23T12:26:40Z")),
            ("1700000000123", Ok("2023-11-14T22:13:20.123Z")),
        ] {
            let got = parse_datetime_text(text)
                .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true));
            assert_eq!(got, expected.map(str::to_owned), "{text}");
        }
        // Past a signed 64-bit number the digits are read as a date, as the hosted API reads them.
        let past = parse_datetime_text("9223372036854775808").unwrap_err();
        assert_ne!(past, AFTER_YEAR_9999);
    }

    #[test]
    fn a_time_outside_the_years_1_to_9999_is_refused() {
        // Unix time in microseconds, which reads as milliseconds of the year 57938.
        for (number, expected) in [
            (json!(1_766_200_000_000_000_i64), Err(AFTER_YEAR_9999)),
            (json!(1_766_200_000_000_000.5), Err(AFTER_YEAR_9999)),
            (json!(253_402_300_800_000_i64), Err(AFTER_YEAR_9999)),
            (
                json!(253_402_300_799_999_i64),
                Ok(at("9999-12-31T23:59:59.999Z")),
            ),
            (json!(u64::MAX), Err(AFTER_YEAR_9999)),
            (json!(f64::MAX), Err(AFTER_YEAR_9999)),
            (
                json!(-62_135_596_800_000_i64),
                Ok(at("0001-01-01T00:00:00Z")),
            ),
            (json!(-62_135_596_800_001_i64), Err(IN_YEAR_0)),
            (json!(-62_135_596_800_000.5), Err(IN_YEAR_0)),
            (json!(-62_167_219_200_000_i64), Err(IN_YEAR_0)),
            (json!(-62_167_219_200_001_i64), Err(BEFORE_YEAR_0)),
            (json!(-1e14), Err(BEFORE_YEAR_0)),
            (json!(f64::MIN), Err(BEFORE_YEAR_0)),
            (json!(1_766_200_000), Ok(at("2025-12-20T03:06:40Z"))),
            (
                json!(1_766_200_000_000.5),
                Ok(at("2025-12-20T03:06:40.0005Z")),
            ),
        ] {
            let number = number.as_number().unwrap();
            assert_eq!(unix_time(number), expected, "{number}");
        }
        for (text, expected) in [
            ("0000-01-01", Err(IN_YEAR_0)),
            ("0000-12-31T23:30:00-01:00", Err(IN_YEAR_0)),
            ("0000-02-30", Err("day value is outside expected range")),
            ("1766200000000000.5", Err(AFTER_YEAR_9999)),
            ("-62135596801000.5", Err(IN_YEAR_0)),
            // Written in those years, though in UTC it is before or past them.
            (
                "0001-01-01T00:30:00+01:00",
                Ok(at("0001-01-01T00:30:00Z") - Duration::hours(1)),
            ),
            (
                "9999-12-31T23:30:00-01:00",
                Ok(at("9999-12-31T23:30:00Z") + Duration::hours(1)),
            ),
        ] {
            assert_eq!(parse_datetime_text(text), expected, "{text}");
        }
    }
}
