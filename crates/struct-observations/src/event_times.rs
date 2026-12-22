//! When a batch's events happened, kept coarsely: where in `observation_events` its rows are if an
//! earlier copy of it was stored. A resent batch carries the same event times, and the table is
//! partitioned and sorted by them.

const NANOS_PER_SLOT: u64 = 10_000_000_000;
/// The most ranges kept, so a query stays short whatever times a sender gives.
const MAX_RANGES: usize = 16;

/// The 10 s slots (the table's sort key's) that hold a set of event times, as ordered ranges, both
/// ends included. Past [`MAX_RANGES`] the closest ranges are joined, so the ranges always hold
/// every time and may hold more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventTimes(Vec<(u64, u64)>);

/// Any time.
impl Default for EventTimes {
    fn default() -> Self {
        Self(vec![(0, u64::MAX / NANOS_PER_SLOT)])
    }
}

impl EventTimes {
    /// The times, in Unix nanoseconds; any time when there are none.
    pub fn of(times: impl IntoIterator<Item = u64>) -> Self {
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for time in times {
            let slot = time / NANOS_PER_SLOT;
            match ranges.last_mut() {
                Some(last) if last.0 <= slot && slot <= last.1 + 1 => last.1 = last.1.max(slot),
                _ => ranges.push((slot, slot)),
            }
        }
        Self::joined(ranges)
    }

    /// Every time any of `all` holds.
    pub(crate) fn union<'a>(all: impl IntoIterator<Item = &'a EventTimes>) -> Self {
        Self::joined(
            all.into_iter()
                .flat_map(|times| &times.0)
                .copied()
                .collect(),
        )
    }

    fn joined(mut ranges: Vec<(u64, u64)>) -> Self {
        if ranges.is_empty() {
            return Self::default();
        }
        ranges.sort_unstable();
        ranges.dedup_by(|next, last| {
            let touching = next.0 <= last.1 + 1;
            if touching {
                last.1 = last.1.max(next.1);
            }
            touching
        });
        if ranges.len() > MAX_RANGES {
            // Split only at the widest gaps.
            let mut gaps: Vec<usize> = (1..ranges.len()).collect();
            gaps.sort_unstable_by_key(|&next| {
                std::cmp::Reverse(ranges[next].0 - ranges[next - 1].1)
            });
            gaps.truncate(MAX_RANGES - 1);
            gaps.sort_unstable();
            let starts = std::iter::once(0).chain(gaps.iter().copied());
            let ends = gaps.iter().copied().chain([ranges.len()]);
            ranges = starts
                .zip(ends)
                .map(|(start, end)| (ranges[start].0, ranges[end - 1].1))
                .collect();
        }
        ranges.shrink_to_fit();
        Self(ranges)
    }

    /// The condition that `Timestamp` is within these times. A stored time is at most `i64::MAX`
    /// nanoseconds, as the rows are written.
    pub(crate) fn condition(&self) -> String {
        let most = i64::MAX as u64;
        self.0
            .iter()
            .map(|&(first, last)| {
                let from = first.saturating_mul(NANOS_PER_SLOT).min(most);
                let to = last
                    .saturating_mul(NANOS_PER_SLOT)
                    .saturating_add(NANOS_PER_SLOT - 1)
                    .min(most);
                format!(
                    "(Timestamp >= fromUnixTimestamp64Nano({from}) \
                     AND Timestamp <= fromUnixTimestamp64Nano({to}))"
                )
            })
            .collect::<Vec<_>>()
            .join(" OR ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    fn at(slots: &[u64]) -> EventTimes {
        EventTimes::of(slots.iter().map(|slot| slot * NANOS_PER_SLOT))
    }

    #[test]
    fn times_are_kept_as_ranges_of_ten_seconds() {
        let times = EventTimes::of([25, 31, 7, 100, 9].map(|s| s * SECOND));
        assert_eq!(times.0, [(0, 0), (2, 3), (10, 10)]);
        assert_eq!(
            EventTimes::of([12 * SECOND]).condition(),
            "(Timestamp >= fromUnixTimestamp64Nano(10000000000) \
             AND Timestamp <= fromUnixTimestamp64Nano(19999999999))"
        );
        let both = EventTimes::union([&at(&[1, 2]), &at(&[3, 9])]);
        assert_eq!(both.0, [(1, 3), (9, 9)]);
    }

    #[test]
    fn many_ranges_join_across_their_smallest_gaps_and_lose_no_time() {
        // Pairs two slots apart, each pair 100 slots from the next.
        let slots: Vec<u64> = (0..20).flat_map(|i| [i * 100, i * 100 + 2]).collect();
        let times = at(&slots);
        assert_eq!(times.0.len(), MAX_RANGES);
        for slot in &slots {
            assert!(times.0.iter().any(|(a, b)| a <= slot && slot <= b));
        }
        let few: Vec<u64> = (0..16).flat_map(|i| [i * 100, i * 100 + 2]).collect();
        let expected: Vec<(u64, u64)> = (0..16).map(|i| (i * 100, i * 100 + 2)).collect();
        assert_eq!(at(&few).0, expected);
    }

    #[test]
    fn a_time_past_what_the_table_holds_is_searched_where_it_is_stored() {
        let past = EventTimes::of([u64::MAX]).condition();
        assert!(past.contains(&format!("<= fromUnixTimestamp64Nano({})", i64::MAX)));
        assert!(past.contains(&format!(">= fromUnixTimestamp64Nano({})", i64::MAX)));
        assert_eq!(EventTimes::of([]), EventTimes::default());
    }
}
