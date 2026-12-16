//! Resolve `IN catalog('<name>')` from a `named-set-timeline/1` timeline. For example,
//! `deprecated_models` changes as model deprecation dates pass. Use the current UTC date even for
//! a check catching up on an older point. Outside the timeline's range, refuse the check rather
//! than guessing from the nearest entry.

use struct_ql::json::Json;
use struct_ql::Timestamp;

/// The timeline's schema.
pub const SCHEMA: &str = "named-set-timeline/1";

/// A date as days since 1970-01-01.
pub type Day = i64;

/// Why a timeline file can't be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineError(pub String);

/// A date the timeline doesn't cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutsideRange {
    pub name: String,
    pub date: String,
    pub scanned: (String, String),
}

/// One named set's members by date.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedSetTimeline {
    pub name: String,
    pub from: Day,
    pub through: Day,
    /// Each change supplies ordered members from its effective date onward.
    pub changes: Vec<(Day, Vec<String>)>,
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
pub fn days_from_civil(year: i64, month: i64, day: i64) -> Day {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD` as a [`Day`]; None for anything else or an impossible date.
pub fn parse_date(text: &str) -> Option<Day> {
    let mut parts = text.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return None;
    }
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if !(digits(y) && digits(m) && digits(d)) {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days_in_month = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    (1..=days_in_month)
        .contains(&d)
        .then(|| days_from_civil(y, m, d))
}

/// A [`Day`] as `YYYY-MM-DD` (Hinnant's `civil_from_days`).
pub fn format_date(day: Day) -> String {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// UTC calendar date at `at`.
pub fn utc_date(at: Timestamp) -> Day {
    at.unix_micros().div_euclid(86_400_000_000)
}

impl NamedSetTimeline {
    /// Reads a `named-set-timeline/1` file: every change dated, strictly ascending, the first at or
    /// before the scanned range's start so that every scanned date has members.
    pub fn from_json(text: &str) -> Result<NamedSetTimeline, TimelineError> {
        let bad = |what: &str| TimelineError(format!("a named-set timeline {what}"));
        let doc = Json::parse(text).map_err(|e| bad(&format!("that isn't JSON: {e:?}")))?;
        if doc.get("schema").and_then(Json::as_str) != Some(SCHEMA) {
            return Err(bad(&format!("whose schema isn't {SCHEMA}")));
        }
        let name = doc
            .get("name")
            .and_then(Json::as_str)
            .ok_or_else(|| bad("without a name"))?
            .to_string();
        let date = |v: Option<&Json>, what: &str| {
            v.and_then(Json::as_str)
                .and_then(parse_date)
                .ok_or_else(|| bad(&format!("whose {what} isn't a YYYY-MM-DD date")))
        };
        let scanned = doc.get("scanned").ok_or_else(|| bad("without scanned"))?;
        let from = date(scanned.get("from"), "scanned.from")?;
        let through = date(scanned.get("through"), "scanned.through")?;
        if through < from {
            return Err(bad("whose scanned range ends before it starts"));
        }
        let mut changes: Vec<(Day, Vec<String>)> = Vec::new();
        for change in doc
            .get("changes")
            .and_then(Json::as_array)
            .ok_or_else(|| bad("without changes"))?
        {
            let day = date(change.get("from"), "change's from")?;
            if changes.last().is_some_and(|(previous, _)| *previous >= day) {
                return Err(bad("whose changes aren't in ascending date order"));
            }
            let members = change
                .get("members")
                .and_then(Json::as_array)
                .ok_or_else(|| bad("with a change without members"))?
                .iter()
                .map(|m| m.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| bad("with a member that isn't a string"))?;
            changes.push((day, members));
        }
        match changes.first() {
            Some((first, _)) if *first <= from => {}
            _ => return Err(bad("with no change at or before its scanned range's start")),
        }
        Ok(NamedSetTimeline {
            name,
            from,
            through,
            changes,
        })
    }

    /// The members on `date`: those of the last change at or before it, inside the scanned range only.
    pub fn members_on(&self, date: Day) -> Result<&[String], OutsideRange> {
        let outside = || OutsideRange {
            name: self.name.clone(),
            date: format_date(date),
            scanned: (format_date(self.from), format_date(self.through)),
        };
        if date < self.from || date > self.through {
            return Err(outside());
        }
        self.changes
            .iter()
            .rev()
            .find(|(day, _)| *day <= date)
            .map(|(_, members)| members.as_slice())
            .ok_or_else(outside)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"schema": "named-set-timeline/1", "name": "deprecated_models",
        "scanned": {"from": "2026-10-20", "through": "2026-10-25"},
        "changes": [{"from": "2026-10-14", "members": ["a", "c", "z"]},
                    {"from": "2026-10-23", "members": ["a", "z"]}]}"#;

    #[test]
    fn a_date_reads_the_last_change_at_or_before_it_and_nothing_outside_the_scan() {
        let timeline = NamedSetTimeline::from_json(SAMPLE).unwrap();
        let day = |s: &str| parse_date(s).unwrap();
        assert_eq!(
            timeline.members_on(day("2026-10-20")).unwrap(),
            ["a", "c", "z"]
        );
        assert_eq!(
            timeline.members_on(day("2026-10-22")).unwrap(),
            ["a", "c", "z"]
        );
        assert_eq!(timeline.members_on(day("2026-10-23")).unwrap(), ["a", "z"]);
        assert_eq!(timeline.members_on(day("2026-10-25")).unwrap(), ["a", "z"]);
        let outside = timeline.members_on(day("2026-10-26")).unwrap_err();
        assert_eq!(outside.date, "2026-10-26");
        assert!(timeline.members_on(day("2026-10-19")).is_err());
    }

    #[test]
    fn dates_round_trip_and_bad_files_are_refused() {
        for text in ["1970-01-01", "2026-02-28", "2028-02-29", "2026-12-31"] {
            assert_eq!(format_date(parse_date(text).unwrap()), text);
        }
        assert_eq!(parse_date("2026-02-29"), None);
        assert_eq!(
            utc_date(Timestamp::parse_iso("2026-10-22T23:59:59.999999Z").unwrap()),
            parse_date("2026-10-22").unwrap()
        );
        let late_start = SAMPLE.replace("2026-10-14", "2026-10-21");
        assert!(NamedSetTimeline::from_json(&late_start).is_err());
        let unordered = SAMPLE.replace("2026-10-23", "2026-10-13");
        assert!(NamedSetTimeline::from_json(&unordered).is_err());
    }
}
