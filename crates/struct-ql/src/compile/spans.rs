//! Time intervals for condition queries (SEMANTICS.md §1).
//!
//! - A monitor window `w` at evaluation time `t` covers `(t - w, t]`; with `shift: s` it covers
//!   `(t - s - w, t - s]`.
//! - Times are bound into SQL as `DateTime64(9, 'UTC')` text with microseconds ([`Timestamp::ts`]).
//!
//! - Time-series buckets are `[b, b + step)`, aligned to multiples of `step` from the Unix epoch;
//!   only buckets overlapping the span are kept, and edge buckets are clipped to it.

use crate::time::Timestamp;

/// `spans.DT64`.
pub const DT64: &str = "DateTime64(9, 'UTC')";

/// `spans.Span`: a time interval with explicit end inclusivity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: Timestamp,
    pub end: Timestamp,
    pub lo_inc: bool,
    pub hi_inc: bool,
}

impl Span {
    /// `Span.window(end, seconds)`: `(end - seconds, end]`; None outside the representable times.
    pub fn window(end: Timestamp, seconds: i64) -> Option<Span> {
        Some(Span {
            start: end.minus_seconds(seconds)?,
            end,
            lo_inc: false,
            hi_inc: true,
        })
    }

    /// `Span.absolute(start, end)`: `[start, end)`.
    pub fn absolute(start: Timestamp, end: Timestamp) -> Span {
        Span {
            start,
            end,
            lo_inc: true,
            hi_inc: false,
        }
    }

    /// `Span.shifted(seconds)`: the same interval moved `seconds` earlier.
    pub fn shifted(&self, seconds: i64) -> Option<Span> {
        Some(Span {
            start: self.start.minus_seconds(seconds)?,
            end: self.end.minus_seconds(seconds)?,
            ..*self
        })
    }

    /// `Span.contains(t)`.
    pub fn contains(&self, t: Timestamp) -> bool {
        let lo = if self.lo_inc {
            t >= self.start
        } else {
            t > self.start
        };
        let hi = if self.hi_inc {
            t <= self.end
        } else {
            t < self.end
        };
        lo && hi
    }

    /// `Span.seconds`: `(end - start).total_seconds()`, correctly rounded.
    pub fn seconds(&self) -> f64 {
        crate::time::micros_to_seconds(self.end.unix_micros() - self.start.unix_micros())
    }
}

/// `timedelta(seconds=step)` in microseconds, for a step Python can bucket by: None for a step of
/// zero (Python divides by it) or less (its buckets walk back until `datetime` overflows) and past
/// `timedelta`'s 999,999,999 days.
fn bucket_width(step: i64) -> Option<i128> {
    const MAX_TIMEDELTA_SECONDS: i64 = 86_400 * 1_000_000_000 - 1;
    (1..=MAX_TIMEDELTA_SECONDS)
        .contains(&step)
        .then(|| i128::from(step) * 1_000_000)
}

/// The instant `micros` after the epoch, when `datetime` holds it (else Python's `OverflowError`).
fn instant(micros: i128) -> Option<Timestamp> {
    Timestamp::from_unix_micros(i64::try_from(micros).ok()?)
}

/// `spans.bucket_count`: how many buckets [`bucket_spans`] returns for `span`, without building
/// them. None where Python raises (a step [`bucket_width`] refuses, a bucket edge outside
/// `datetime`'s range) and for a negative step.
pub fn bucket_count(span: &Span, step: i64) -> Option<i64> {
    if span.start == span.end {
        return Some(i64::from(span.lo_inc && span.hi_inc));
    }
    let width = bucket_width(step)?;
    let (start, end) = (
        i128::from(span.start.unix_micros()),
        i128::from(span.end.unix_micros()),
    );
    // first = _EPOCH + ((span.start - _EPOCH) // width) * width
    let first = start.div_euclid(width) * width;
    instant(first)?;
    // -(-(end - first) // width): the buckets that start before the end
    let n = -((first - end).div_euclid(width));
    // first + n * width == span.end: the instant at the end, when included
    let last = first + n * width;
    instant(last)?;
    i64::try_from(n + i128::from(last == end && span.hi_inc)).ok()
}

/// `datetime.fromtimestamp((span.start.timestamp() // step) * step, timezone.utc)`: the start of the
/// bucket that holds `span.start`, as [`bucket_spans`] (and `series._halves`) align it, in floats:
/// the floor, before 1970 too. None where Python raises (a step [`bucket_width`] refuses, a time
/// outside `datetime`'s range).
pub(crate) fn first_bucket(span: &Span, step: i64) -> Option<Timestamp> {
    bucket_width(step)?;
    // Within datetime's range the product is a whole number of seconds below 2^53, and its
    // microseconds an exact double.
    let floor_seconds =
        crate::pyfmt::float_floordiv(span.start.timestamp(), step as f64) * step as f64;
    let micros = floor_seconds * 1e6;
    if !(micros >= i64::MIN as f64 && micros < i64::MAX as f64) {
        return None;
    }
    Timestamp::from_unix_micros(micros as i64)
}

/// `spans.bucket_spans`: buckets `[b, b + step)` aligned to the epoch that overlap `span`, each
/// clipped to it, as (bucket start, clipped piece) in time order. When `span` includes its end and
/// the end falls on a bucket boundary, the last piece is the single instant `[end, end]`. None where
/// Python raises (a step [`bucket_width`] refuses, a bucket outside `datetime`'s range) and for a
/// negative step. One piece per bucket: bound the count with [`bucket_count`] first.
pub fn bucket_spans(span: &Span, step: i64) -> Option<Vec<(Timestamp, Span)>> {
    let width = bucket_width(step)?;
    let mut out = Vec::new();
    let mut b = first_bucket(span, step)?;
    while b < span.end || (b == span.end && span.hi_inc) {
        let (lo, lo_inc) = if b > span.start {
            (b, true)
        } else {
            (span.start, span.lo_inc)
        };
        // b + width <= span.end: Python raises when b + width leaves datetime's range.
        let next = instant(i128::from(b.unix_micros()) + width)?;
        let (hi, hi_inc) = if next <= span.end {
            (next, false)
        } else {
            (span.end, span.hi_inc)
        };
        let piece = Span {
            start: lo,
            end: hi,
            lo_inc,
            hi_inc,
        };
        if piece.start < piece.end || (piece.start == piece.end && piece.lo_inc && piece.hi_inc) {
            out.push((b, piece));
        }
        b = next;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_epoch_aligned_and_clipped() {
        let t = Timestamp::parse_iso("2026-10-28T10:00:00Z").unwrap();
        let w = Span::window(t, 150).unwrap(); // (09:57:30, 10:00]
        let pieces = bucket_spans(&w, 60).unwrap();
        let shown: Vec<(String, String, bool, String, bool)> = pieces
            .iter()
            .map(|(b, p)| (b.iso(), p.start.iso(), p.lo_inc, p.end.iso(), p.hi_inc))
            .collect();
        assert_eq!(
            shown,
            vec![
                (
                    "2026-10-28T09:57:00Z".into(),
                    "2026-10-28T09:57:30Z".into(),
                    false,
                    "2026-10-28T09:58:00Z".into(),
                    false
                ),
                (
                    "2026-10-28T09:58:00Z".into(),
                    "2026-10-28T09:58:00Z".into(),
                    true,
                    "2026-10-28T09:59:00Z".into(),
                    false
                ),
                (
                    "2026-10-28T09:59:00Z".into(),
                    "2026-10-28T09:59:00Z".into(),
                    true,
                    "2026-10-28T10:00:00Z".into(),
                    false
                ),
                (
                    "2026-10-28T10:00:00Z".into(),
                    "2026-10-28T10:00:00Z".into(),
                    true,
                    "2026-10-28T10:00:00Z".into(),
                    true
                ),
            ]
        );
        assert_eq!(bucket_count(&w, 60), Some(4));
        let half_open = Span::absolute(t.minus_seconds(120).unwrap(), t);
        assert_eq!(bucket_count(&half_open, 60), Some(2));
        assert_eq!(bucket_spans(&half_open, 60).map(|p| p.len()), Some(2));
    }
}
