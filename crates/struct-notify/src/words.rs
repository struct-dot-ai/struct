//! The words every sender shares: statuses, durations, numbers, and the sentences for a breach
//! that recovered before it was delivered, a monitor that can't run, and a group that stopped
//! reporting.
//!
//! Receivers have parsed these strings for a long time, so each is kept exactly: numbers are
//! written as the reference sender writes them (`5`, not `5.0`, in a threshold; `734.0` as a
//! value), times are UTC, and durations round down to whole units.

use chrono::{DateTime, Utc};

use crate::delivery::{Action, Delivery, Deprecation, Firing, Threshold};

/// The reason a firing closed when its can't-run notice closed because a check succeeded.
pub(crate) const CHECKS_SUCCEEDED: &str = "checks_succeeded";

/// `firing` or `resolved`: the action's own status, before a recovered breach is considered.
pub(crate) fn action_status(action: Action) -> &'static str {
    match action {
        Action::AllClear => "resolved",
        Action::Page | Action::Repeat => "firing",
    }
}

/// The status a webhook sends: `resolved` for an all-clear, and for a breach that recovered before
/// it was delivered (it is already over); otherwise `firing`. A reminder keeps `firing`, so
/// receivers don't see a new alert each time.
pub(crate) fn dispatch_status(delivery: &Delivery) -> &'static str {
    if delivery.recovered {
        "resolved"
    } else {
        action_status(delivery.action)
    }
}

/// A number as messages write it: whole numbers without a decimal point (`5`), others as the
/// shortest decimal that reads back the same (`0.25`, `1e-05`).
pub(crate) fn number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 {
        if value == 0.0 {
            return "0".to_string();
        }
        // Every digit of the whole number, as an integer prints.
        return format!("{value:.0}");
    }
    float(value)
}

/// A float as it prints: the shortest decimal that reads back the same, with `.0` on a whole
/// number, in exponent form below 1e-4 and from 1e16 (`734.0`, `0.25`, `1e-05`, `1e+16`, `nan`).
pub(crate) fn float(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_string();
    }
    // `{:e}` writes the shortest digits that read back the same: `-7.342857e2`.
    let exponential = format!("{value:e}");
    let (mantissa, exponent) = exponential
        .split_once('e')
        .expect("an exponential float has an exponent");
    let exponent: i32 = exponent.parse().expect("an exponent is a number");
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    // Where the decimal point falls in `digits`.
    let point = exponent + 1;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if point <= -4 || point > 16 {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        out.push_str(&format!("e{sign}{:02}", exponent.unsigned_abs()));
    } else if point <= 0 {
        out.push_str("0.");
        out.push_str(&"0".repeat(point.unsigned_abs() as usize));
        out.push_str(&digits);
    } else {
        let point = point as usize;
        if point >= digits.len() {
            out.push_str(&digits);
            out.push_str(&"0".repeat(point - digits.len()));
            out.push_str(".0");
        } else {
            out.push_str(&digits[..point]);
            out.push('.');
            out.push_str(&digits[point..]);
        }
    }
    out
}

/// The threshold as words: `> 5`. A monitor without one reads as a single space, as it always has.
pub(crate) fn threshold(threshold: Option<&Threshold>) -> String {
    match threshold {
        Some(threshold) => format!(
            "{} {}",
            threshold.comparator.symbol(),
            number(threshold.value)
        ),
        None => " ".to_string(),
    }
}

/// A human duration, rounded down: `45 seconds`, `12 minutes`, `2 hours`, `1 day`.
pub(crate) fn duration(seconds: i64) -> String {
    if seconds < 60 {
        return format!("{seconds} seconds");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes} minute{}", plural(minutes));
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours} hour{}", plural(hours));
    }
    let days = hours / 24;
    format!("{days} day{}", plural(days))
}

fn plural(count: i64) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// Whole seconds from `earlier` to `later`, never negative.
pub(crate) fn seconds_between(earlier: DateTime<Utc>, later: DateTime<Utc>) -> i64 {
    (later - earlier).num_seconds().max(0)
}

/// Characters stripped from the ends of a name or an error: whitespace, and the four ASCII
/// separators that count as whitespace too.
fn is_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

/// `text` without the whitespace at either end.
pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// The first `characters` characters of `text`.
pub(crate) fn first_characters(text: &str, characters: usize) -> &str {
    match text.char_indices().nth(characters) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// Who resolved the firing by hand, when the evaluator recorded it.
pub(crate) fn resolved_by(firing: &Firing) -> Option<&str> {
    firing
        .resolved_by
        .as_deref()
        .map(strip)
        .filter(|who| !who.is_empty())
}

fn reason(firing: &Firing) -> Option<&str> {
    firing.resolved_reason.as_deref()
}

/// Closed by the no-data timeout: the data went silent long enough to auto-resolve.
pub(crate) fn no_data_timeout(firing: &Firing) -> bool {
    reason(firing) == Some("no_data_timeout")
}

/// `2026-11-04 10:00:00–10:00:01 UTC`, or both dates when the span crosses midnight.
fn span(started: DateTime<Utc>, ended: DateTime<Utc>) -> String {
    if started.date_naive() == ended.date_naive() {
        format!(
            "{}–{} UTC",
            started.format("%Y-%m-%d %H:%M:%S"),
            ended.format("%H:%M:%S")
        )
    } else {
        format!(
            "{} UTC–{} UTC",
            started.format("%Y-%m-%d %H:%M:%S"),
            ended.format("%Y-%m-%d %H:%M:%S")
        )
    }
}

/// How every receiver words a breach that closed before its page was delivered.
pub(crate) struct RecoveredBreach {
    /// The status: `breached 2026-11-04 10:00:00–10:00:01 UTC (7412.5); recovered`.
    pub label: String,
    /// What happened, and that no separate all-clear follows.
    pub sentence: String,
    /// False when it closed some other way (by hand, a disable or a delete, the group stopped
    /// reporting): no recovery mark is shown then.
    pub recovered: bool,
}

/// The wording of a recovered breach, when this delivery is one.
pub(crate) fn recovered_breach(delivery: &Delivery) -> Option<RecoveredBreach> {
    if !delivery.recovered {
        return None;
    }
    let firing = &delivery.firing;
    let started = firing.started_at;
    let ended = firing.ended_at.unwrap_or(started);
    let no_data = firing.no_data;
    let mut recovered = false;
    let outcome = if firing.expired {
        "stopped reporting".to_string()
    } else if reason(firing) == Some("manual") {
        match resolved_by(firing) {
            Some(who) => format!("resolved by {who}"),
            None => "resolved by hand".to_string(),
        }
    } else if let Some(how) = reason(firing).and_then(|reason| reason.strip_prefix("monitor_")) {
        format!("closed: monitor {}", how.replace('_', " "))
    } else if reason(firing) == Some("no_data_timeout") {
        "auto-resolved (data went silent)".to_string()
    } else {
        recovered = true;
        if no_data { "data resumed" } else { "recovered" }.to_string()
    };
    let verb = if no_data { "no data" } else { "breached" };
    let value = match firing.value {
        Some(value) if !no_data => format!(" ({})", number(value)),
        _ => String::new(),
    };
    let label = format!("{verb} {}{value}; {outcome}", span(started, ended));
    let took = duration(seconds_between(started, ended));
    let what = if no_data {
        "It had no data"
    } else {
        "It breached"
    };
    let from = started.format("%Y-%m-%d %H:%M:%S");
    let to = ended.format("%Y-%m-%d %H:%M:%S");
    let sentence = if recovered {
        format!(
            "{what} from {from} UTC to {to} UTC ({took}) and was over before this alert could be \
             delivered. This is the only message about it; no separate all-clear follows."
        )
    } else {
        format!(
            "{what} from {from} UTC until {to} UTC ({took}), when it was {outcome}, before this \
             alert could be delivered. This is the only message about it; no separate all-clear \
             follows."
        )
    };
    Some(RecoveredBreach {
        label,
        sentence,
        recovered,
    })
}

/// For a monitor that can't run, the status every receiver shows: `can't run` while it is open,
/// `running again` when a successful check closed it, `notice closed` when it closed another way.
pub(crate) fn cannot_run_status(delivery: &Delivery) -> Option<&'static str> {
    delivery.firing.cannot_run.as_ref()?;
    if action_status(delivery.action) != "resolved" {
        return Some("can't run");
    }
    Some(if reason(&delivery.firing) == Some(CHECKS_SUCCEEDED) {
        "running again"
    } else {
        "notice closed"
    })
}

/// For a monitor that can't run, the sentence its message says.
pub(crate) fn cannot_run_text(delivery: &Delivery) -> Option<String> {
    let error = delivery.firing.cannot_run.as_deref()?;
    if action_status(delivery.action) != "resolved" {
        let error = if error.is_empty() {
            "its checks fail"
        } else {
            error
        };
        let error = strip(error).trim_end_matches('.');
        return Some(format!(
            "This monitor can't run: {error}. It can't alert until this is fixed."
        ));
    }
    let firing = &delivery.firing;
    Some(match reason(firing) {
        Some(CHECKS_SUCCEEDED) => {
            "This monitor runs again: its checks succeed, so it can alert again.".to_string()
        }
        Some("manual") => match resolved_by(firing) {
            Some(who) => format!("The can't-run notice was closed by {who}."),
            None => "The can't-run notice was closed by hand.".to_string(),
        },
        Some(reason) if reason.starts_with("monitor_") => format!(
            "The can't-run notice was closed: the monitor was {}.",
            reason["monitor_".len()..].replace('_', " ")
        ),
        Some(reason) if !reason.is_empty() => format!(
            "The can't-run notice was closed ({}).",
            reason.replace('_', " ")
        ),
        _ => "The can't-run notice was closed.".to_string(),
    })
}

/// One sentence for a group that stopped reporting: `No data from this group since 2026-10-29
/// 21:05 UTC (24 hours); closed as expired, not resolved.`
pub(crate) fn stopped_reporting(firing: &Firing, now: DateTime<Utc>) -> String {
    let Some(since) = firing.missing_since else {
        return "No data from this group for the expiry window; closed as expired, not resolved."
            .to_string();
    };
    let ended = firing.ended_at.unwrap_or(now);
    format!(
        "No data from this group since {} ({}); closed as expired, not resolved.",
        since.format("%Y-%m-%d %H:%M UTC"),
        duration(seconds_between(since, ended))
    )
}

/// How long a no-data alert's data has been silent by `until`: `12 minutes`.
pub(crate) fn silent_for(firing: &Firing, until: DateTime<Utc>) -> String {
    let since = firing.no_data_since.unwrap_or(firing.started_at);
    duration(seconds_between(since, until))
}

/// One line per new row an alert shows, at most `limit`: time, service, severity and the start of
/// the body.
pub(crate) fn new_row_lines(firing: &Firing, limit: usize) -> Vec<String> {
    let Some(new_rows) = &firing.new_rows else {
        return Vec::new();
    };
    new_rows
        .rows
        .iter()
        .take(limit)
        .map(|row| {
            let service = row.service.as_deref().filter(|text| !text.is_empty());
            let severity = row.severity.as_deref().filter(|text| !text.is_empty());
            format!(
                "{} {} {}: {}",
                row.timestamp,
                service.unwrap_or("-"),
                severity.unwrap_or("-"),
                first_characters(&row.body, 200)
            )
        })
        .collect()
}

/// When a deprecated model retires: `retires 2026-10-23 (openai)`, or every provider's date when
/// several retire it.
pub(crate) fn retirement(deprecation: &Deprecation) -> String {
    if let Some(by_provider) = deprecation
        .eol_by_provider
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        return format!("retiring ({by_provider})");
    }
    match deprecation
        .provider
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        Some(provider) => format!("retires {} ({provider})", deprecation.eol_at),
        None => format!("retires {}", deprecation.eol_at),
    }
}

/// A non-empty deprecation replacement.
pub(crate) fn replacement(deprecation: &Deprecation) -> Option<&str> {
    deprecation
        .replacement
        .as_deref()
        .filter(|text| !text.is_empty())
}

/// Where a message links: the monitor's page, or the receivers' settings for a test. None when the
/// installation has no web address.
pub(crate) fn link(delivery: &Delivery) -> Option<String> {
    let base = delivery.web_url.as_deref()?;
    let base = base.trim_end_matches('/');
    Some(if delivery.test {
        format!("{base}/settings?tab=notification-groups")
    } else {
        format!("{base}/monitors/{}", delivery.monitor.id)
    })
}

/// A UTC time as alert receivers expect it: `2026-11-04T10:00:00Z`, without fractions.
pub(crate) fn rfc3339_seconds(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_as_the_reference_sender_prints_them() {
        let cases = [
            (5.0, "5", "5.0"),
            (-0.0, "0", "-0.0"),
            (0.25, "0.25", "0.25"),
            (734.2857142857143, "734.2857142857143", "734.2857142857143"),
            (1e-5, "1e-05", "1e-05"),
            (0.0001, "0.0001", "0.0001"),
            (1.5e-7, "1.5e-07", "1.5e-07"),
            (1e16, "10000000000000000", "1e+16"),
            (1e15, "1000000000000000", "1000000000000000.0"),
            (123456789.125, "123456789.125", "123456789.125"),
            (-2.5, "-2.5", "-2.5"),
            (f64::NAN, "nan", "nan"),
            (f64::INFINITY, "inf", "inf"),
        ];
        for (value, as_number, as_float) in cases {
            assert_eq!(number(value), as_number, "number({value})");
            assert_eq!(float(value), as_float, "float({value})");
        }
    }

    #[test]
    fn durations_round_down_to_whole_units() {
        assert_eq!(duration(0), "0 seconds");
        assert_eq!(duration(59), "59 seconds");
        assert_eq!(duration(60), "1 minute");
        assert_eq!(duration(3599), "59 minutes");
        assert_eq!(duration(3600), "1 hour");
        assert_eq!(duration(86_399), "23 hours");
        assert_eq!(duration(86_400), "1 day");
        assert_eq!(duration(3 * 86_400 + 5), "3 days");
    }

    #[test]
    fn strip_treats_the_ascii_separators_as_space() {
        assert_eq!(strip("\u{1f} disk full.\u{a0}\n"), "disk full.");
        assert_eq!(first_characters("héllo", 2), "hé");
        assert_eq!(first_characters("hi", 5), "hi");
    }
}
