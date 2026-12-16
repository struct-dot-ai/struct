//! Base-2 exponential histograms (OpenTelemetry's `ExponentialHistogram`), the only histogram an
//! Observation has: no bucket edges anywhere, readers ask for p50, p95 and the like (decided by
//! the user on 2026-11-18). The index mapping and rescaling are OpenTelemetry Python 1.45.1's
//! (`exponential_histogram/mapping`, `_ExponentialBucketHistogramAggregation`), with its defaults:
//! at most 160 buckets, starting at scale 20 and halving the resolution (scale minus one) until
//! the values seen fit. One difference: a native series starts every interval at scale 20, where
//! an OpenTelemetry aggregation keeps the scale it last fell to, so a native point is never coarser.
//!
//! Observation histograms take only non-negative values (the language gates them), so a series
//! keeps the zero count and positive buckets; its negative buckets are always empty.

/// Most buckets a series keeps: OpenTelemetry's default.
pub const MAX_SIZE: usize = 160;
/// The finest scale, where a series starts: OpenTelemetry's default and maximum.
pub const MAX_SCALE: i32 = 20;
/// The coarsest scale OpenTelemetry maps: base 2^1024.
const MIN_SCALE: i32 = -10;

const MANTISSA_WIDTH: u32 = 52;
const MANTISSA_MASK: u64 = (1 << MANTISSA_WIDTH) - 1;
const EXPONENT_BIAS: i32 = 1023;
const MIN_NORMAL_EXPONENT: i32 = -EXPONENT_BIAS + 1;
const MAX_NORMAL_EXPONENT: i32 = EXPONENT_BIAS;

fn exponent(value: f64) -> i32 {
    // The 11 exponent bits fit an i32; the cast cannot truncate.
    (((value.to_bits() >> MANTISSA_WIDTH) & 0x7ff) as i32).wrapping_sub(EXPONENT_BIAS)
}

/// `a - b`, which 64 bits always hold for two 32-bit indexes.
fn diff(a: i32, b: i32) -> i64 {
    i64::from(a).wrapping_sub(i64::from(b))
}

/// The last index of a window of `len` buckets from `offset`.
fn last(offset: i32, len: usize) -> i32 {
    offset.saturating_add(i32::try_from(len).unwrap_or(i32::MAX).saturating_sub(1))
}

fn mantissa(value: f64) -> u64 {
    value.to_bits() & MANTISSA_MASK
}

/// The index of the bucket holding a positive, finite `value` at `scale`: bucket `i` holds
/// `(base^i, base^(i+1)]`, `base = 2^(2^-scale)`. Exactly OpenTelemetry's mapping.
pub fn map_to_index(value: f64, scale: i32) -> i32 {
    if scale <= 0 {
        let shift = scale.unsigned_abs();
        if value < f64::MIN_POSITIVE {
            let index = MIN_NORMAL_EXPONENT >> shift;
            return if shift < 2 {
                index.wrapping_sub(1)
            } else {
                index
            };
        }
        // An exact power of two is the upper edge of the bucket below.
        let correction = if mantissa(value) == 0 { -1 } else { 0 };
        return exponent(value).wrapping_add(correction) >> shift;
    }
    let shift = scale.unsigned_abs();
    let min_normal = MIN_NORMAL_EXPONENT.wrapping_shl(shift);
    if value <= f64::MIN_POSITIVE {
        return min_normal.wrapping_sub(1);
    }
    if mantissa(value) == 0 {
        return exponent(value).wrapping_shl(shift).wrapping_sub(1);
    }
    let max_normal = MAX_NORMAL_EXPONENT
        .wrapping_add(1)
        .wrapping_shl(shift)
        .wrapping_sub(1);
    let factor = (1.0 / std::f64::consts::LN_2) * f64::from(1u32 << shift.min(30));
    // `floor` of a finite value within the normal range fits an i32 at scale 20.
    let index = (value.ln() * factor).floor();
    if index >= f64::from(max_normal) {
        max_normal
    } else {
        index as i32
    }
}

/// How much coarser the scale must get for indexes `low..=high` to fit `MAX_SIZE` buckets.
fn scale_change(mut low: i32, mut high: i32) -> u32 {
    let mut change = 0u32;
    while diff(high, low) >= MAX_SIZE as i64 {
        high >>= 1;
        low >>= 1;
        change = change.saturating_add(1);
    }
    change
}

/// A series' exponential histogram for the interval, beside its bucket row: the row holds the
/// counts of buckets `offset .. offset + len` at `scale`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Exponential {
    pub scale: i32,
    pub zero_count: u64,
    pub offset: i32,
    pub len: usize,
}

impl Default for Exponential {
    fn default() -> Self {
        Self {
            scale: MAX_SCALE,
            zero_count: 0,
            offset: 0,
            len: 0,
        }
    }
}

impl Exponential {
    /// Makes the row's buckets `change` times coarser, merging counts in place: a bucket's new
    /// position is never after its old one, so one pass in order does it.
    fn downscale(&mut self, row: &mut [u64], change: u32) {
        if change == 0 {
            return;
        }
        let change = change.min(31);
        let first = self.offset >> change;
        let mut len = 0usize;
        for position in 0..self.len {
            let Some(count) = row.get(position).copied() else {
                break;
            };
            if let Some(cell) = row.get_mut(position) {
                *cell = 0;
            }
            let index = i64::from(self.offset).saturating_add(position as i64);
            let target =
                usize::try_from((index >> change).saturating_sub(i64::from(first))).unwrap_or(0);
            if let Some(cell) = row.get_mut(target) {
                *cell = cell.saturating_add(count);
            }
            len = len.max(target.saturating_add(1));
        }
        self.offset = first;
        self.len = len;
        self.scale = self.scale.saturating_sub(change as i32).max(MIN_SCALE);
    }

    /// Records one positive, finite value. `row` is the series' `MAX_SIZE` counts. Allocates
    /// nothing: a value outside the window first makes the scale coarser until everything fits,
    /// as OpenTelemetry does.
    pub fn record(&mut self, row: &mut [u64], value: f64) {
        let mut index = map_to_index(value, self.scale);
        if self.len > 0 {
            let start = self.offset;
            let end = last(start, self.len);
            let (low, high) = if index < start {
                (index, end)
            } else if index > end {
                (start, index)
            } else {
                (start, end)
            };
            let change = scale_change(low, high);
            if change > 0 {
                self.downscale(row, change);
                index = map_to_index(value, self.scale);
            }
        }
        if self.len == 0 {
            self.offset = index;
            self.len = 1;
        } else if index < self.offset {
            // Move the window's counts up to make room below.
            let shift = usize::try_from(diff(self.offset, index)).unwrap_or(0);
            for position in (0..self.len).rev() {
                let count = row.get(position).copied().unwrap_or(0);
                if let Some(cell) = row.get_mut(position.saturating_add(shift)) {
                    *cell = count;
                }
            }
            for cell in row.iter_mut().take(shift) {
                *cell = 0;
            }
            self.offset = index;
            self.len = self.len.saturating_add(shift);
        } else {
            let span = usize::try_from(diff(index, self.offset)).unwrap_or(0);
            self.len = self.len.max(span.saturating_add(1));
        }
        let position = usize::try_from(diff(index, self.offset)).unwrap_or(0);
        if let Some(cell) = row.get_mut(position) {
            *cell = cell.saturating_add(1);
        }
    }

    /// The scale a series that recorded only zeros reports, as OpenTelemetry's does: 0.
    pub fn reported_scale(&self) -> i32 {
        if self.len == 0 {
            0
        } else {
            self.scale
        }
    }
}

/// Two series' buckets merged into one histogram (the batcher's overflow merge), at a common
/// scale that fits `MAX_SIZE` buckets. Allocates; never on the caller.
pub fn merge(
    into: &mut Exponential,
    into_row: &mut Vec<u64>,
    from: &Exponential,
    from_row: &[u64],
) {
    into.zero_count = into.zero_count.saturating_add(from.zero_count);
    if from.len == 0 {
        return;
    }
    into_row.resize(MAX_SIZE, 0);
    let mut from = *from;
    let mut from_row = from_row.to_vec();
    from_row.resize(MAX_SIZE, 0);
    if into.len == 0 {
        let zero = into.zero_count;
        *into = from;
        into.zero_count = zero;
        into_row.copy_from_slice(&from_row);
        return;
    }
    // A common scale first, then coarser still if the two windows together are too wide.
    let common = into.scale.min(from.scale);
    into.downscale(into_row, into.scale.saturating_sub(common).unsigned_abs());
    from.downscale(
        &mut from_row,
        from.scale.saturating_sub(common).unsigned_abs(),
    );
    let low = into.offset.min(from.offset);
    let high = last(into.offset, into.len).max(last(from.offset, from.len));
    let change = scale_change(low, high);
    into.downscale(into_row, change);
    from.downscale(&mut from_row, change);
    let low = into.offset.min(from.offset);
    let high = last(into.offset, into.len).max(last(from.offset, from.len));
    let mut merged = vec![0u64; MAX_SIZE];
    for (state, row) in [(*into, into_row.as_slice()), (from, from_row.as_slice())] {
        for (position, count) in row.iter().take(state.len).enumerate() {
            let index = i64::from(state.offset).saturating_add(position as i64);
            let target = usize::try_from(index.wrapping_sub(i64::from(low))).unwrap_or(0);
            if let Some(cell) = merged.get_mut(target) {
                *cell = cell.saturating_add(*count);
            }
        }
    }
    into.offset = low;
    into.len = usize::try_from(diff(high, low).wrapping_add(1)).unwrap_or(0);
    *into_row = merged;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_match_opentelemetry_at_both_kinds_of_scale() {
        // Exact powers of two sit at the top of the bucket below.
        assert_eq!(map_to_index(1.0, 0), -1);
        assert_eq!(map_to_index(2.0, 0), 0);
        assert_eq!(map_to_index(3.0, 0), 1);
        assert_eq!(map_to_index(4.0, 0), 1);
        assert_eq!(map_to_index(4.0, -1), 0);
        assert_eq!(map_to_index(1.0, 20), -1);
        assert_eq!(map_to_index(2.0, 20), (1 << 20) - 1);
        // sqrt(2) is the boundary between the two buckets of (1, 2] at scale 1.
        assert_eq!(map_to_index(1.5, 1), 1);
        assert_eq!(map_to_index(1.2, 1), 0);
        assert_eq!(map_to_index(1.42, 1), 1);
    }

    #[test]
    fn a_spread_of_values_downscales_until_it_fits() {
        let mut state = Exponential::default();
        let mut row = vec![0u64; MAX_SIZE];
        for value in [1.0, 2.0, 1000.0, 1e6, 0.001] {
            state.record(&mut row, value);
        }
        assert!(state.scale < MAX_SCALE && state.len <= MAX_SIZE);
        assert_eq!(row.iter().sum::<u64>(), 5);
        // Every value sits in the bucket its index names at the final scale.
        for value in [1.0, 2.0, 1000.0, 1e6, 0.001] {
            let position = map_to_index(value, state.scale) - state.offset;
            assert!(position >= 0 && (position as usize) < state.len);
            assert!(row[position as usize] > 0);
        }
    }

    #[test]
    fn merging_two_series_keeps_every_count_at_a_common_scale() {
        let (mut a, mut b) = (Exponential::default(), Exponential::default());
        let (mut ra, mut rb) = (vec![0u64; MAX_SIZE], vec![0u64; MAX_SIZE]);
        for value in [1.0, 1.5, 3.0] {
            a.record(&mut ra, value);
        }
        for value in [500.0, 1e5] {
            b.record(&mut rb, value);
        }
        b.zero_count = 2;
        merge(&mut a, &mut ra, &b, &rb);
        assert_eq!(ra.iter().sum::<u64>(), 5);
        assert_eq!(a.zero_count, 2);
        assert!(a.len <= MAX_SIZE && a.scale <= b.scale.min(MAX_SCALE));
    }
}
