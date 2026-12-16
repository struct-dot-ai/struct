//! UTC instants with microsecond precision, in Python `datetime`'s range (years 1 to 9999).
//!
//! Every Struct QL time is an aware UTC `datetime` once `compile.spans.utc` has read it, so one
//! integer of microseconds since the Unix epoch holds it exactly. Arithmetic that leaves the range
//! is `None`, where Python raises `OverflowError`.

use std::fmt;

const MICROS_PER_SECOND: i64 = 1_000_000;
const SECONDS_PER_DAY: i64 = 86_400;
/// 0001-01-01T00:00:00Z
const MIN_MICROS: i64 = -62_135_596_800 * MICROS_PER_SECOND;
/// 9999-12-31T23:59:59.999999Z
const MAX_MICROS: i64 = 253_402_300_799 * MICROS_PER_SECOND + 999_999;

/// `timedelta(microseconds=micros).total_seconds()`: Python's int true division `micros / 10**6`,
/// correctly rounded to the nearest double (ties to even) for every `i64`. Within ±2^53 the cast and
/// the division round once; past it the cast would round first, so the quotient is rounded from its
/// exact binary expansion.
pub fn micros_to_seconds(micros: i64) -> f64 {
    const MILLION: u128 = 1_000_000;
    if micros.unsigned_abs() <= 1 << 53 {
        return micros as f64 / 1e6;
    }
    let a = u128::from(micros.unsigned_abs());
    // Scale so the quotient has at least 55 bits: 53 kept, a rounding bit, and one more.
    let bits = 128 - a.leading_zeros() as i32;
    let shift = 76 - bits; // a < 2^bits, 10^6 < 2^20: the quotient is at least 2^55
    let scaled = a << shift;
    let q = scaled / MILLION;
    let sticky = !scaled.is_multiple_of(MILLION);
    let extra = (128 - q.leading_zeros() as i32) - 53;
    let mut mantissa = q >> extra;
    let rest = q & ((1u128 << extra) - 1);
    let half = 1u128 << (extra - 1);
    let mut exponent = extra - shift;
    if rest > half || (rest == half && (sticky || mantissa & 1 == 1)) {
        mantissa += 1;
        if mantissa == 1u128 << 53 {
            mantissa >>= 1;
            exponent += 1;
        }
    }
    // The mantissa has at most 53 bits and the scale is a power of two: both conversions are exact.
    let magnitude = (mantissa as f64) * 2f64.powi(exponent);
    if micros < 0 {
        -magnitude
    } else {
        magnitude
    }
}

/// Timestamp arithmetic left Python `datetime`'s representable range (years 1 to 9999), where
/// Python raises `OverflowError`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimestampOverflow;

impl fmt::Display for TimestampOverflow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("timestamp out of representable range (years 1 to 9999)")
    }
}

impl std::error::Error for TimestampOverflow {}

/// An instant (UTC), microseconds since 1970-01-01T00:00:00Z.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    /// The instant `micros` after the epoch, when Python's `datetime` can hold it.
    pub fn from_unix_micros(micros: i64) -> Option<Timestamp> {
        (MIN_MICROS..=MAX_MICROS)
            .contains(&micros)
            .then_some(Timestamp(micros))
    }

    /// A UTC civil time, when it's a valid date in range.
    pub fn from_civil(
        year: i64,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
        micro: u32,
    ) -> Option<Timestamp> {
        // Python's `datetime` holds years 1 to 9999; bound the year before any calendar arithmetic.
        if !(1..=9999).contains(&year)
            || !(1..=12).contains(&month)
            || day == 0
            || day > days_in_month(year, month)
            || hour > 23
            || minute > 59
            || second > 59
            || micro > 999_999
        {
            return None;
        }
        let days = days_from_civil(year, month, day);
        let seconds = days
            .checked_mul(SECONDS_PER_DAY)?
            .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?;
        Timestamp::from_unix_micros(
            seconds
                .checked_mul(MICROS_PER_SECOND)?
                .checked_add(i64::from(micro))?,
        )
    }

    pub fn unix_micros(self) -> i64 {
        self.0
    }

    /// `datetime.timestamp()`: seconds since the epoch, correctly rounded.
    pub fn timestamp(self) -> f64 {
        micros_to_seconds(self.0)
    }

    /// `self - seconds`, or None outside the range (Python's `OverflowError`).
    pub fn minus_seconds(self, seconds: i64) -> Option<Timestamp> {
        let micros = seconds.checked_mul(MICROS_PER_SECOND)?;
        Timestamp::from_unix_micros(self.0.checked_sub(micros)?)
    }

    /// `self + micros` microseconds, or None outside the range.
    pub fn plus_micros(self, micros: i64) -> Option<Timestamp> {
        Timestamp::from_unix_micros(self.0.checked_add(micros)?)
    }

    /// (year, month, day, hour, minute, second, microsecond)
    pub fn civil(self) -> (i64, u32, u32, u32, u32, u32, u32) {
        let days = self.0.div_euclid(MICROS_PER_SECOND * SECONDS_PER_DAY);
        let rest = self.0.rem_euclid(MICROS_PER_SECOND * SECONDS_PER_DAY);
        let (year, month, day) = civil_from_days(days);
        let seconds = rest / MICROS_PER_SECOND;
        let micro = rest % MICROS_PER_SECOND;
        // Each part is bounded by the day, so the casts can't truncate.
        (
            year,
            month,
            day,
            u32::try_from(seconds / 3600).unwrap_or(0),
            u32::try_from(seconds / 60 % 60).unwrap_or(0),
            u32::try_from(seconds % 60).unwrap_or(0),
            u32::try_from(micro).unwrap_or(0),
        )
    }

    /// `compile.spans.ts`: a `DateTime64` parameter value, `2026-10-28 10:05:00.000000`.
    pub fn ts(self) -> String {
        let (y, mo, d, h, mi, s, us) = self.civil();
        format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{us:06}")
    }

    /// `compile.spans.iso`: a bucket label, `2026-10-28T10:05:00Z`.
    pub fn iso(self) -> String {
        let (y, mo, d, h, mi, s, _) = self.civil();
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
    }

    /// `compile.spans.iso_us`: a row timestamp, `2026-10-28T10:05:00.123456Z`.
    pub fn iso_us(self) -> String {
        let (y, mo, d, h, mi, s, us) = self.civil();
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{us:06}Z")
    }

    /// `datetime.isoformat()` of the aware UTC datetime: `2026-10-28T10:05:00+00:00`, with
    /// `.ffffff` only when the microsecond isn't zero.
    pub fn isoformat(self) -> String {
        let (y, mo, d, h, mi, s, us) = self.civil();
        if us == 0 {
            format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
        } else {
            format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{us:06}+00:00")
        }
    }

    /// Read an ISO 8601 time with a UTC offset (`Z` or `±HH:MM`; `2026-10-28T10:00:00.5+02:00`),
    /// or without one, read as UTC (`compile.spans.utc` reads a naive time as UTC). A `T` or a
    /// space separates date and time; up to six fraction digits.
    pub fn parse_iso(text: &str) -> Option<Timestamp> {
        let bytes = text.as_bytes();
        let num = |from: usize, len: usize| -> Option<u32> {
            let part = text.get(from..from.checked_add(len)?)?;
            if part.bytes().all(|b| b.is_ascii_digit()) {
                part.parse().ok()
            } else {
                None
            }
        };
        let year = i64::from(num(0, 4)?);
        if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
            return None;
        }
        let month = num(5, 2)?;
        let day = num(8, 2)?;
        if !matches!(bytes.get(10), Some(b'T') | Some(b't') | Some(b' '))
            || bytes.get(13) != Some(&b':')
            || bytes.get(16) != Some(&b':')
        {
            return None;
        }
        let hour = num(11, 2)?;
        let minute = num(14, 2)?;
        let second = num(17, 2)?;
        let mut i = 19;
        let mut micro = 0u32;
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            let start = i;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            let digits = text.get(start..i)?;
            if digits.is_empty() || digits.len() > 6 {
                return None;
            }
            let mut padded = digits.to_string();
            while padded.len() < 6 {
                padded.push('0');
            }
            micro = padded.parse().ok()?;
        }
        let local = Timestamp::from_civil(year, month, day, hour, minute, second, micro)?;
        let rest = text.get(i..)?;
        let offset_seconds: i64 = match rest {
            "" | "Z" | "z" => 0,
            _ => {
                let sign = match rest.as_bytes().first() {
                    Some(b'+') => 1,
                    Some(b'-') => -1,
                    _ => return None,
                };
                if rest.len() != 6 || rest.as_bytes().get(3) != Some(&b':') {
                    return None;
                }
                let oh = i64::from(num(i + 1, 2)?);
                let om = i64::from(num(i + 4, 2)?);
                if oh > 23 || om > 59 {
                    return None;
                }
                sign * (oh * 3600 + om * 60)
            }
        };
        local.minus_seconds(offset_seconds)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.iso_us())
    }
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The proleptic Gregorian date `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (
        year,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_parses() {
        let t = Timestamp::parse_iso("2026-10-28T10:00:00Z").unwrap();
        assert_eq!(t.ts(), "2026-10-28 10:00:00.000000");
        assert_eq!(t.iso(), "2026-10-28T10:00:00Z");
        assert_eq!(
            t.minus_seconds(900).unwrap().ts(),
            "2026-10-28 09:45:00.000000"
        );
        let t2 = Timestamp::parse_iso("2026-10-28T12:00:00.5+02:00").unwrap();
        assert_eq!(t2.iso_us(), "2026-10-28T10:00:00.500000Z");
        assert_eq!(t2.isoformat(), "2026-10-28T10:00:00.500000+00:00");
        assert_eq!(
            Timestamp::parse_iso("1970-01-01T00:00:00Z")
                .unwrap()
                .unix_micros(),
            0
        );
        assert_eq!(
            Timestamp::parse_iso("1969-12-31T23:59:59.999999Z")
                .unwrap()
                .unix_micros(),
            -1
        );
        assert_eq!(
            Timestamp::parse_iso("0001-01-01T00:00:00Z")
                .unwrap()
                .unix_micros(),
            MIN_MICROS
        );
        assert_eq!(
            Timestamp::parse_iso("9999-12-31T23:59:59.999999Z")
                .unwrap()
                .unix_micros(),
            MAX_MICROS
        );
        assert!(Timestamp::parse_iso("2026-02-29T00:00:00Z").is_none());
        assert!(Timestamp::parse_iso("0001-01-01T00:00:00Z")
            .unwrap()
            .minus_seconds(1)
            .is_none());
        assert_eq!(t.timestamp(), 1_793_181_600.0);
    }
}
