//! Time zones as Python's `zoneinfo` reads them, from the IANA rules compiled into the crate.
//!
//! A card writes a few times on a clock of its own choosing: a chart's hour ticks, a log line's time,
//! the end of a mute that lasts until 9 AM tomorrow. Python reads the zone with
//! `zoneinfo.ZoneInfo(name)`; [`Zone`] reads the same names from chrono-tz's copy of the IANA
//! database, compiled in, so no file of the machine is read and the answer is the same everywhere.
//! A zone whose rules changed between Python's copy of the database and this one answers
//! differently for the times the change touches; the crate's README lists them.

use chrono::{DateTime, Datelike, LocalResult, NaiveDateTime, Offset, TimeDelta, TimeZone, Utc};
use chrono_tz::{OffsetName, Tz};

/// An IANA time zone, such as `America/Los_Angeles`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zone(Tz);

/// An instant on a zone's clock: what `at.astimezone(ZoneInfo(name))` holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Local {
    /// The date and time the zone's clock shows.
    pub wall: NaiveDateTime,
    /// Python's `fold`: true for the second time the clock shows a wall time it shows twice, in the
    /// hour after it is set back.
    pub fold: bool,
    /// `utcoffset()`: east of UTC is positive.
    pub offset: TimeDelta,
    /// `tzname()`: the zone's abbreviation then (`PST`, `AEDT`), or the offset in digits where the
    /// zone has no letters for it (`+0545`, `-03`).
    pub abbreviation: String,
}

impl Zone {
    /// `ZoneInfo(name)`. `None` for a name that is not an IANA zone, where Python raises
    /// `ZoneInfoNotFoundError`, or `ValueError` for a name that is not a relative path.
    pub fn named(name: &str) -> Option<Zone> {
        name.parse::<Tz>().ok().map(Zone)
    }

    /// The zone's IANA name.
    pub fn name(&self) -> &'static str {
        self.0.name()
    }

    /// `at.astimezone(ZoneInfo(name))`: `at` on this zone's clock. `None` when the clock would show
    /// a year outside Python's 1 to 9999 (`OverflowError`).
    pub fn local(&self, at: DateTime<Utc>) -> Option<Local> {
        let offset = self.0.offset_from_utc_datetime(&at.naive_utc());
        let seconds = offset.fix().local_minus_utc();
        let wall = at
            .naive_utc()
            .checked_add_signed(TimeDelta::seconds(i64::from(seconds)))?;
        if !(1..=9999).contains(&wall.year()) {
            return None;
        }
        let fold = matches!(
            self.0.from_local_datetime(&wall),
            LocalResult::Ambiguous(_, second) if second.naive_utc() == at.naive_utc()
        );
        let abbreviation = offset
            .abbreviation()
            .map_or_else(|| digits(seconds), str::to_string);
        Some(Local {
            wall,
            fold,
            offset: TimeDelta::seconds(i64::from(seconds)),
            abbreviation,
        })
    }

    /// `datetime(..., tzinfo=ZoneInfo(name), fold=fold).astimezone(timezone.utc)`: the instant this
    /// zone's clock shows `wall`. A wall time the clock shows twice is the first (`fold` false) or
    /// the second; one the clock skips is read with the offset from before the change (`fold` false)
    /// or after it, as PEP 495 says. `None` outside Python's years 1 to 9999 (`OverflowError`).
    pub fn instant(&self, wall: NaiveDateTime, fold: bool) -> Option<DateTime<Utc>> {
        let at = match self.0.from_local_datetime(&wall) {
            LocalResult::Single(at) => at.naive_utc(),
            LocalResult::Ambiguous(first, second) => {
                if fold {
                    second.naive_utc()
                } else {
                    first.naive_utc()
                }
            }
            LocalResult::None => {
                // The clock skips `wall`: the offsets before and after the change are the two that
                // `wall` reads as, and the clock moves forward, so the earlier offset is the smaller.
                let first = self.offset_at(wall)?;
                let second = self.offset_at(wall.checked_sub_signed(first)?)?;
                let offset = if fold {
                    first.max(second)
                } else {
                    first.min(second)
                };
                wall.checked_sub_signed(offset)?
            }
        };
        (1..=9999).contains(&at.year()).then(|| at.and_utc())
    }

    /// The zone's offset at the instant `at` (UTC).
    fn offset_at(&self, at: NaiveDateTime) -> Option<TimeDelta> {
        let seconds = self.0.offset_from_utc_datetime(&at).fix().local_minus_utc();
        Some(TimeDelta::seconds(i64::from(seconds)))
    }
}

/// An offset as the IANA rules name one that has no letters (zic's `%z`): a sign and two digits of
/// hours, then minutes and seconds only when they are not zero (`-03`, `+0545`, `+00`).
fn digits(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let total = seconds.unsigned_abs();
    let (hours, minutes, rest) = (total / 3600, total / 60 % 60, total % 60);
    if rest != 0 {
        format!("{sign}{hours:02}{minutes:02}{rest:02}")
    } else if minutes != 0 {
        format!("{sign}{hours:02}{minutes:02}")
    } else {
        format!("{sign}{hours:02}")
    }
}
