//! When to try a batch again, and how long one attempt may take.
//! Pure functions: the sender loop supplies the clock and the random draw, so every
//! rule here is tested without a network or a sleep.
#![forbid(unsafe_code)]

use std::time::Duration;

/// Each batch gets one retry budget, from its first attempt.
pub const RETRY_BUDGET: Duration = Duration::from_secs(60);
/// The first backoff's ceiling; each later one doubles, up to `BACKOFF_MAX`.
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const BACKOFF_MAX_SECONDS: f64 = 30.0;
/// The last attempt starts this long before the budget ends (or a tenth of a shorter budget).
const LAST_ATTEMPT_SECONDS: f64 = 1.0;
/// Connecting, the TLS handshake included, may take this long on every attempt.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A whole attempt, from connecting to the last byte of the answer: this, plus one second for
/// every 64 KiB of compressed body, so a slow uplink can still send a large batch.
const REQUEST_TIMEOUT_BASE_SECONDS: u64 = 10;
const REQUEST_TIMEOUT_BYTES_PER_SECOND: usize = 64 << 10;

/// How long one attempt may take from connecting to the end of the answer, for a body of
/// `body_len` bytes: `base` (10 s by default) plus 1 s per 64 KiB, rounded up. A 1 MiB batch gets
/// 26 s.
fn request_timeout_from(base: Duration, body_len: usize) -> Duration {
    let chunks = body_len.div_ceil(REQUEST_TIMEOUT_BYTES_PER_SECOND);
    let extra = u64::try_from(chunks).unwrap_or(u64::MAX);
    base.saturating_add(Duration::from_secs(extra))
}

/// The tunable parts of the rule. Struct's values are `Policy::default()`; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub budget: Duration,
    pub initial_backoff: Duration,
    /// The whole-attempt timeout before the body's share: 10 s.
    pub attempt_base: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            budget: RETRY_BUDGET,
            initial_backoff: INITIAL_BACKOFF,
            attempt_base: Duration::from_secs(REQUEST_TIMEOUT_BASE_SECONDS),
        }
    }
}

impl Policy {
    /// One attempt's whole timeout for a body of `body_len` bytes ([`request_timeout_from`]).
    pub fn attempt_timeout(&self, body_len: usize) -> Duration {
        request_timeout_from(self.attempt_base, body_len)
    }

    /// Seconds to wait before the next attempt, or `None` when the budget can't cover one.
    ///
    /// `attempt` is the number of attempts made so far (at least 1), `remaining` the seconds left
    /// in the batch's budget, `uniform` a draw in `[0, 1)`. The backoff is drawn from the upper
    /// half of a ceiling that doubles per attempt (equal jitter), at least `retry_after` when the
    /// server sent one. A long backoff is cut short so the last attempt falls at the end of the
    /// budget; otherwise doubling would give up as much as 30 s early. A `Retry-After` the budget
    /// can't honour ends the batch now, rather than sending before the server asked.
    pub fn next_delay(
        &self,
        attempt: u32,
        retry_after: Option<f64>,
        remaining: f64,
        uniform: f64,
    ) -> Option<f64> {
        let budget = self.budget.as_secs_f64();
        let room = remaining - LAST_ATTEMPT_SECONDS.min(budget / 10.0);
        if room.is_nan() || room <= 0.0 || retry_after.is_some_and(|after| after > room) {
            return None;
        }
        let exponent = i32::try_from(attempt.saturating_sub(1).min(16)).unwrap_or(16);
        let ceiling =
            BACKOFF_MAX_SECONDS.min(self.initial_backoff.as_secs_f64() * 2f64.powi(exponent));
        let draw = if (0.0..1.0).contains(&uniform) {
            uniform
        } else {
            0.0
        };
        let delay = ceiling / 2.0 + draw * ceiling / 2.0;
        Some(room.min(retry_after.map_or(delay, |after| delay.max(after))))
    }
}

/// A `Retry-After` header's wait in seconds, never negative: either form RFC 9110 allows, a
/// number of seconds or an HTTP date (`now_unix` is the wall clock, in seconds since 1970). `None`
/// for anything else, including a non-finite number and a date no calendar holds.
pub fn retry_after_seconds(value: &str, now_unix: f64) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let seconds = match value.parse::<f64>() {
        Ok(seconds) => seconds,
        Err(_) => http_date(value)? - now_unix,
    };
    seconds.is_finite().then_some(seconds.max(0.0))
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Seconds since 1970 for an HTTP date: IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`), RFC 850
/// (`Sunday, 06-Nov-94 08:49:37 GMT`) or asctime (`Sun Nov  6 08:49:37 1994`). As Python's
/// `email.utils.parsedate_to_datetime`, which today's sender uses, a numeric zone (`+0100`,
/// `-0000`) is accepted, and a date with no zone is UTC.
fn http_date(value: &str) -> Option<f64> {
    let words: Vec<&str> = value
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|word| !word.is_empty())
        .collect();
    let (day, month, year, clock, zone) = match words.as_slice() {
        // IMF-fixdate and RFC 2822: weekday, day, month, year, time, zone.
        [_, day, month, year, clock, rest @ ..] if day.parse::<u32>().is_ok() => {
            (*day, *month, *year, *clock, rest.first().copied())
        }
        // RFC 850: weekday, day-month-year, time, zone.
        [_, date, clock, rest @ ..] if date.contains('-') => {
            let mut parts = date.split('-');
            let (day, month, year) = (parts.next()?, parts.next()?, parts.next()?);
            if parts.next().is_some() {
                return None;
            }
            (day, month, year, *clock, rest.first().copied())
        }
        // asctime: weekday, month, day, time, year (no zone: UTC).
        [_, month, day, clock, year] => (*day, *month, *year, *clock, None),
        _ => return None,
    };
    let day: u32 = day.parse().ok()?;
    // The abbreviation or the full name, nothing else.
    let month = MONTHS.iter().zip(MONTH_NAMES).position(|(short, long)| {
        month.eq_ignore_ascii_case(short) || month.eq_ignore_ascii_case(long)
    })?;
    let mut year: i64 = year.parse().ok()?;
    if (0..100).contains(&year) {
        // RFC 850's two-digit years, as Python reads them: 69 and later are 19xx.
        year = year.checked_add(if year < 69 { 2000 } else { 1900 })?;
    }
    let mut clock = clock.split(':');
    let hour: u32 = clock.next()?.parse().ok()?;
    let minute: u32 = clock.next()?.parse().ok()?;
    let second: u32 = clock.next().map_or(Some(0), |s| s.parse().ok())?;
    if clock.next().is_some() {
        return None;
    }
    if !(1..=9999).contains(&year)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let offset = match zone {
        None => 0,
        Some(zone) if zone.eq_ignore_ascii_case("gmt") || zone.eq_ignore_ascii_case("utc") => 0,
        Some(zone) => numeric_zone(zone)?,
    };
    let days = days_from_civil(year, u32::try_from(month).ok()?.checked_add(1)?, day)?;
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour).checked_mul(3_600)?)?
        .checked_add(i64::from(minute).checked_mul(60)?)?
        .checked_add(i64::from(second))?
        .checked_sub(offset)?;
    // An i64 of seconds is exact in an f64 only up to 2^53; past that no calendar is meant.
    (seconds.unsigned_abs() < (1_u64 << 53)).then_some(seconds as f64)
}

/// Days in `month` (0 for January) of a proleptic Gregorian `year`.
fn days_in_month(year: i64, month: usize) -> u32 {
    let leap = year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0);
    match month {
        1 if leap => 29,
        1 => 28,
        3 | 5 | 8 | 10 => 30,
        _ => 31,
    }
}

/// A `+hhmm` or `-hhmm` zone as seconds east of UTC.
fn numeric_zone(zone: &str) -> Option<i64> {
    let (sign, digits) = match zone.as_bytes().first()? {
        b'+' => (1_i64, zone.get(1..)?),
        b'-' => (-1_i64, zone.get(1..)?),
        _ => return None,
    };
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i64 = digits.get(..2)?.parse().ok()?;
    let minutes: i64 = digits.get(2..)?.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    sign.checked_mul(
        hours
            .checked_mul(3_600)?
            .checked_add(minutes.checked_mul(60)?)?,
    )
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let year = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = year.div_euclid(400);
    let year_of_era = year.checked_sub(era.checked_mul(400)?)?;
    let month = i64::from(month);
    let shifted = if month > 2 {
        month.checked_sub(3)?
    } else {
        month.checked_add(9)?
    };
    let day_of_year = shifted
        .checked_mul(153)?
        .checked_add(2)?
        .checked_div(5)?
        .checked_add(i64::from(day))?
        .checked_sub(1)?;
    let day_of_era = year_of_era
        .checked_mul(365)?
        .checked_add(year_of_era / 4)?
        .checked_sub(year_of_era / 100)?
        .checked_add(day_of_year)?;
    era.checked_mul(146_097)?
        .checked_add(day_of_era)?
        .checked_sub(719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(budget: f64, initial: f64) -> Policy {
        Policy {
            budget: Duration::from_secs_f64(budget),
            initial_backoff: Duration::from_secs_f64(initial),
            ..Policy::default()
        }
    }

    #[test]
    fn a_request_gets_ten_seconds_and_one_more_per_64_kib() {
        assert_eq!(
            Policy::default().attempt_timeout(0),
            Duration::from_secs(10)
        );
        assert_eq!(
            Policy::default().attempt_timeout(1),
            Duration::from_secs(11)
        );
        assert_eq!(
            Policy::default().attempt_timeout(64 << 10),
            Duration::from_secs(11)
        );
        assert_eq!(
            Policy::default().attempt_timeout((64 << 10) + 1),
            Duration::from_secs(12)
        );
        assert_eq!(
            Policy::default().attempt_timeout(1 << 20),
            Duration::from_secs(26)
        );
    }

    #[test]
    fn the_backoff_doubles_with_equal_jitter_up_to_thirty_seconds() {
        let p = policy(600.0, 1.0);
        assert_eq!(p.next_delay(1, None, 500.0, 0.0), Some(0.5));
        let top = p.next_delay(1, None, 500.0, 0.999_999).unwrap_or_default();
        assert!((top - 0.999_999_5).abs() < 1e-9, "{top}");
        assert_eq!(p.next_delay(2, None, 500.0, 0.0), Some(1.0));
        assert_eq!(p.next_delay(3, None, 500.0, 0.0), Some(2.0));
        assert_eq!(p.next_delay(9, None, 500.0, 0.0), Some(15.0));
        assert_eq!(p.next_delay(40, None, 500.0, 0.0), Some(15.0));
    }

    #[test]
    fn a_long_backoff_is_cut_so_the_last_attempt_falls_at_the_end_of_the_budget() {
        // Python's test: budget 2 s, initial backoff 0.8 s, attempt 5, 1 s left.
        let p = policy(2.0, 0.8);
        let delay = p.next_delay(5, None, 1.0, 0.5).unwrap_or_default();
        assert!((delay - 0.8).abs() < 1e-9, "{delay}");
        assert_eq!(p.next_delay(5, None, 0.1, 0.5), None);
    }

    #[test]
    fn retry_after_is_honoured_and_one_past_the_budget_ends_the_batch() {
        let p = policy(60.0, 1.0);
        assert_eq!(p.next_delay(1, Some(7.0), 50.0, 0.0), Some(7.0));
        assert_eq!(p.next_delay(1, Some(0.1), 50.0, 0.0), Some(0.5));
        assert_eq!(p.next_delay(1, Some(120.0), 59.0, 0.0), None);
    }

    #[test]
    fn an_out_of_range_draw_is_treated_as_zero() {
        let p = policy(60.0, 1.0);
        assert_eq!(p.next_delay(1, None, 50.0, f64::NAN), Some(0.5));
        assert_eq!(p.next_delay(1, None, 50.0, 2.0), Some(0.5));
        assert_eq!(p.next_delay(1, None, f64::NAN, 0.0), None);
    }

    #[test]
    fn retry_after_numbers_as_today() {
        for (value, expected) in [
            ("2", Some(2.0)),
            ("0", Some(0.0)),
            ("-3", Some(0.0)),
            ("1.5", Some(1.5)),
            ("", None),
            ("soon", None),
            ("nan", None),
            ("inf", None),
        ] {
            assert_eq!(retry_after_seconds(value, 0.0), expected, "{value:?}");
        }
    }

    #[test]
    fn retry_after_as_a_date_in_each_form() {
        // 1994-11-06 08:49:37 UTC
        let at = 784_111_777.0;
        for value in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Sun, 06 Nov 1994 08:49:37 -0000",
            "Sun, 06 Nov 1994 09:49:37 +0100",
        ] {
            assert_eq!(retry_after_seconds(value, at - 30.0), Some(30.0), "{value}");
        }
        assert_eq!(
            retry_after_seconds("Sun, 06 Nov 1994 08:49:37 GMT", at + 5.0),
            Some(0.0)
        );
        // Python's two-digit cutoff: 68 is 2068, 69 is 1969 (already past).
        assert_eq!(
            retry_after_seconds("Sunday, 06-Nov-69 08:49:37 GMT", at),
            Some(0.0)
        );
        assert_eq!(
            retry_after_seconds("Sunday, 06-Nov-68 08:49:37 GMT", 3_119_417_377.0 - 30.0),
            Some(30.0)
        );
    }

    #[test]
    fn a_date_past_the_calendar_or_malformed_is_ignored() {
        // Days a month doesn't have, and zones past 23:59.
        for value in [
            "Mon, 31 Nov 2026 10:00:00 GMT",
            "Mon, 30 Feb 2026 10:00:00 GMT",
            "Fri, 29 Feb 2026 10:00:00 GMT",
            "Mon, 02 Nov 2026 10:00:00 +9960",
            "Sun, 06 Nov -1 08:49:37 GMT",
            "Sun, 06 Nov 2094 08:49:60 GMT",
            "Sun, 06 Nov 10000 08:49:37 GMT",
            "Sunday, 06-Nov-94-junk 08:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:37:99 GMT",
            "Sun, 06 Novemberjunk 1994 08:49:37 GMT",
            "Mon, 02 Nov 2026 10:00:00 +2400",
        ] {
            assert_eq!(http_date(value), None, "{value}");
        }
        assert!(http_date("Sunday, 06-November-94 08:49:37 GMT").is_some());
        assert!(http_date("Sat, 29 Feb 2028 10:00:00 GMT").is_some());
        for value in [
            "Tue, 01 Jan 1000000000000 00:00:00 GMT",
            "Sun, 32 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 25:49:37 GMT",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:37 +01",
            "tomorrow",
        ] {
            assert_eq!(retry_after_seconds(value, 0.0), None, "{value}");
        }
    }

    #[test]
    fn days_from_civil_agrees_with_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert_eq!(days_from_civil(2000, 3, 1), Some(11_017));
        assert_eq!(days_from_civil(2026, 11, 17), Some(20_774));
        assert_eq!(days_from_civil(1969, 12, 31), Some(-1));
    }
}
