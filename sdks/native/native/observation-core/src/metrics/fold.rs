//! What delivery's batcher does with a collected set: fold it into the series memory that
//! outlives intervals, and
//! turn it into one point per series.
//!
//! There is one batcher, and it takes sets one at a time in collection order, so this state has
//! one owner and needs no lock. It never touches a set a capture can reach.
//!
//! Output matches OpenTelemetry's Python SDK under today's reader (delta for counters and
//! histograms, cumulative for up-down counters and gauges):
//! - A delta series' first point starts at its first measurement; later points start at the
//!   previous collection, so a series is remembered between intervals. A delta point is sent only
//!   for an interval with measurements.
//! - An up-down counter adds each interval's sum to its running total and sends the total every
//!   interval, measured or not, starting at its first measurement.
//! - A gauge sends its last value every interval, with no start time.
//!
//! Bounds the spec adds: an instrument remembers at most `SERIES_LIMIT` series across intervals,
//! within a separate 8 MiB key-and-bookkeeping budget (apart from the table arenas). New
//! cumulative series past either bound use the overflow series (`series_limit` or
//! `series_unprovisioned`); delta points keep their own attributes and start at the interval's
//! first measurement. Series idle for `IDLE_INTERVALS` are forgotten (`series_evicted`); a
//! returning series starts again at its new first measurement.

use std::collections::HashMap;
use std::sync::Arc;

use super::table::{Aggregate, Instrument, Kind, Num, Series, TableSet, ARENA_MAX, SERIES_LIMIT};

/// Intervals without a measurement after which a remembered series is forgotten.
pub const IDLE_INTERVALS: u32 = 10;
/// Bookkeeping charged per remembered series beside its key bytes.
const SERIES_OVERHEAD: usize = 64;

/// One series' value for one interval, as sent.
#[derive(Clone, Debug, PartialEq)]
pub enum PointValue {
    Sum(Num),
    Gauge(Num),
    /// A base-2 exponential histogram: `buckets` are the positive buckets from `offset` at
    /// `scale`; Observation histograms have no negative buckets.
    Histogram {
        count: u64,
        sum: Num,
        min: f64,
        max: f64,
        scale: i32,
        zero_count: u64,
        offset: i32,
        buckets: Box<[u64]>,
    },
}

/// One metric point: one series of one instrument for one interval.
#[derive(Clone, Debug)]
pub struct Point {
    pub instrument: Arc<Instrument>,
    /// The series' encoded key (`table::decode_key`); empty for the overflow series.
    pub key: Box<[u8]>,
    /// The overflow series: attributes `otel.metric.overflow = true` and nothing else.
    pub overflow: bool,
    pub start_ns: u64,
    pub time_ns: u64,
    /// First sent on this stream: a hint, as delivery is at least once.
    pub new_series: bool,
    pub value: PointValue,
}

/// Counts the fold keeps, per instrument, for the per-definition counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FoldCounts {
    pub series_limit: u64,
    pub series_unprovisioned: u64,
    pub series_evicted: u64,
    pub integer_overflow: u64,
}

#[derive(Clone, Copy, Debug)]
struct Remembered {
    start_ns: u64,
    /// The running total of an up-down counter, or the last value of a gauge. Unused for delta.
    value: Num,
    /// Consecutive folds without a measurement.
    idle: u32,
    /// Whether a point of it was sent: the next delta point starts at the previous collection.
    sent: bool,
    /// The collection sequence of its last measurement.
    measured: u64,
}

impl Remembered {
    fn new(start_ns: u64) -> Self {
        Self {
            start_ns,
            value: Num::Int(0),
            idle: 0,
            sent: false,
            measured: 0,
        }
    }
}

/// A measured interval's aggregate, merged across the series that went to the overflow series
/// (the table's own, and those the memory had no room for).
struct Merged {
    first_ns: u64,
    aggregate: Aggregate,
    buckets: Vec<u64>,
}

impl Merged {
    fn add(&mut self, series: &Series, buckets: Option<&[u64]>, overflowed: &mut bool) {
        self.first_ns = self.first_ns.min(series.first_ns);
        self.aggregate = match (self.aggregate, series.aggregate) {
            (Aggregate::Sum(a), Aggregate::Sum(b)) => Aggregate::Sum(a.add(b, overflowed)),
            // The value measured last, whichever series it went to.
            (Aggregate::Last { value, order }, Aggregate::Last { order: later, .. })
                if order > later =>
            {
                Aggregate::Last { value, order }
            }
            (Aggregate::Last { .. }, last @ Aggregate::Last { .. }) => last,
            (
                Aggregate::Histogram {
                    count: c1,
                    sum: s1,
                    min: n1,
                    max: x1,
                    exponential: mut e1,
                },
                Aggregate::Histogram {
                    count: c2,
                    sum: s2,
                    min: n2,
                    max: x2,
                    exponential: e2,
                },
            ) => {
                // Both onto one scale that holds both windows.
                super::exponential::merge(
                    &mut e1,
                    &mut self.buckets,
                    &e2,
                    buckets.unwrap_or_default(),
                );
                Aggregate::Histogram {
                    count: c1.saturating_add(c2),
                    sum: s1.add(s2, overflowed),
                    min: n1.min(n2),
                    max: x1.max(x2),
                    exponential: e1,
                }
            }
            (kept, _) => kept,
        };
    }
}

/// One series' interval as the fold reads it; `key` is `None` for the overflow series.
#[derive(Clone, Copy)]
struct Measured<'a> {
    key: Option<&'a [u8]>,
    first_ns: u64,
    aggregate: Aggregate,
    buckets: Option<&'a [u64]>,
}

#[derive(Default)]
struct InstrumentMemory {
    instrument: Option<Arc<Instrument>>,
    series: HashMap<Box<[u8]>, Remembered>,
    overflow: Option<Remembered>,
    counts: FoldCounts,
}

/// The series memory that outlives intervals. Owned by the one batcher.
#[derive(Default)]
pub struct Folder {
    /// By encoding ID: a new encoding is a new series, and its memory starts empty.
    instruments: HashMap<[u8; 32], InstrumentMemory>,
    bytes: usize,
}

impl Folder {
    /// Bytes the remembered series hold, charged to the metric memory budget.
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Takes the counts kept since the last call, by instrument.
    pub fn take_counts(&mut self) -> Vec<(Arc<Instrument>, FoldCounts)> {
        self.instruments
            .values_mut()
            .filter(|memory| memory.counts != FoldCounts::default())
            .filter_map(|memory| {
                Some((
                    Arc::clone(memory.instrument.as_ref()?),
                    std::mem::take(&mut memory.counts),
                ))
            })
            .collect()
    }

    /// Folds `set` into the remembered series and returns its points. The set is unchanged;
    /// the batcher clears and gives it back afterwards. An instrument the set has no table for
    /// has left the plan: its memory is dropped.
    pub fn fold(&mut self, set: &TableSet) -> Vec<Point> {
        let present: std::collections::HashSet<[u8; 32]> = set
            .tables()
            .map(|(_, table)| table.instrument.encoding_id)
            .collect();
        let before = self.instruments.len();
        self.instruments.retain(|id, _| present.contains(id));
        if self.instruments.len() != before {
            self.recount();
        }
        let mut points = Vec::new();
        for (_, table) in set.tables() {
            let instrument = Arc::clone(&table.instrument);
            let mut memory = self
                .instruments
                .remove(&instrument.encoding_id)
                .unwrap_or_default();
            memory.instrument = Some(Arc::clone(&instrument));
            let mut overflow: Option<Merged> = None;
            let mut overflowed = false;
            for (series, buckets) in table.series() {
                let Some(key) = set.key_bytes(series) else {
                    continue;
                };
                let measured = Measured {
                    key: Some(key),
                    first_ns: series.first_ns,
                    aggregate: series.aggregate,
                    buckets,
                };
                let cumulative = instrument.kind.cumulative();
                if self.remember(&mut memory, key, series.first_ns, cumulative) {
                    if let Some(remembered) = memory.series.get_mut(key) {
                        let point =
                            Self::point(&instrument, remembered, &measured, set, &mut overflowed);
                        points.extend(point);
                    }
                } else if !cumulative {
                    // A delta series the memory has no room for is still its own series: only
                    // its start time falls back to its first measurement in this interval.
                    let mut unremembered = Remembered::new(series.first_ns);
                    let point = Self::point(
                        &instrument,
                        &mut unremembered,
                        &measured,
                        set,
                        &mut overflowed,
                    );
                    points.extend(point);
                } else {
                    Self::merge(&mut overflow, series, buckets, &mut overflowed);
                }
            }
            if let Some((series, buckets)) = table.overflow() {
                let buckets = (!buckets.is_empty()).then_some(buckets);
                Self::merge(&mut overflow, series, buckets, &mut overflowed);
            }
            if let Some(merged) = overflow {
                let remembered = memory
                    .overflow
                    .get_or_insert_with(|| Remembered::new(merged.first_ns));
                let measured = Measured {
                    key: None,
                    first_ns: merged.first_ns,
                    aggregate: merged.aggregate,
                    buckets: (!merged.buckets.is_empty()).then_some(merged.buckets.as_slice()),
                };
                let point = Self::point(&instrument, remembered, &measured, set, &mut overflowed);
                points.extend(point);
            }
            if overflowed {
                memory.counts.integer_overflow = memory.counts.integer_overflow.saturating_add(1);
            }
            self.age(&instrument, &mut memory, set, &mut points);
            self.instruments.insert(instrument.encoding_id, memory);
        }
        points
    }

    fn merge(
        overflow: &mut Option<Merged>,
        series: &Series,
        buckets: Option<&[u64]>,
        overflowed: &mut bool,
    ) {
        match overflow {
            Some(merged) => merged.add(series, buckets, overflowed),
            None => {
                *overflow = Some(Merged {
                    first_ns: series.first_ns,
                    aggregate: series.aggregate,
                    buckets: buckets.map(<[u64]>::to_vec).unwrap_or_default(),
                });
            }
        }
    }

    /// Whether `key` is remembered, remembering it now if there is room. A cumulative series
    /// with no room is a loss, counted; a delta one only loses its continuous start time.
    fn remember(
        &mut self,
        memory: &mut InstrumentMemory,
        key: &[u8],
        first_ns: u64,
        cumulative: bool,
    ) -> bool {
        if memory.series.contains_key(key) {
            return true;
        }
        if memory.series.len() >= SERIES_LIMIT {
            if cumulative {
                memory.counts.series_limit = memory.counts.series_limit.saturating_add(1);
            }
            return false;
        }
        let cost = key.len().saturating_add(SERIES_OVERHEAD);
        if self.bytes.saturating_add(cost) > ARENA_MAX {
            if cumulative {
                memory.counts.series_unprovisioned =
                    memory.counts.series_unprovisioned.saturating_add(1);
            }
            return false;
        }
        self.bytes = self.bytes.saturating_add(cost);
        memory
            .series
            .insert(Box::from(key), Remembered::new(first_ns));
        true
    }

    /// The point for one measured series, updating its remembered state.
    fn point(
        instrument: &Arc<Instrument>,
        remembered: &mut Remembered,
        measured: &Measured<'_>,
        set: &TableSet,
        overflowed: &mut bool,
    ) -> Option<Point> {
        let Measured {
            key,
            first_ns,
            aggregate,
            buckets,
        } = *measured;
        let new_series = !remembered.sent;
        // Delta: the first interval starts at the first measurement, later ones at the previous
        // collection, which is when this set became active.
        let delta_start = if remembered.sent {
            set.start_ns
        } else {
            first_ns
        };
        remembered.sent = true;
        remembered.idle = 0;
        remembered.measured = set.sequence;
        let (start_ns, value) = match (instrument.kind, aggregate) {
            (Kind::UpDownCounter, Aggregate::Sum(sum)) => {
                remembered.value = remembered.value.add(sum, overflowed);
                (remembered.start_ns, PointValue::Sum(remembered.value))
            }
            (Kind::Gauge, Aggregate::Last { value: last, .. }) => {
                remembered.value = last;
                (0, PointValue::Gauge(last))
            }
            (Kind::Counter, Aggregate::Sum(sum)) => (delta_start, PointValue::Sum(sum)),
            (
                Kind::Histogram,
                Aggregate::Histogram {
                    count,
                    sum,
                    min,
                    max,
                    exponential,
                },
            ) => (
                delta_start,
                PointValue::Histogram {
                    count,
                    sum,
                    min,
                    max,
                    scale: exponential.reported_scale(),
                    zero_count: exponential.zero_count,
                    offset: exponential.offset,
                    buckets: buckets
                        .map(|row| row.iter().take(exponential.len).copied().collect())
                        .unwrap_or_default(),
                },
            ),
            _ => return None,
        };
        Some(Point {
            instrument: Arc::clone(instrument),
            key: key.map(Box::from).unwrap_or_default(),
            overflow: key.is_none(),
            start_ns,
            time_ns: set.end_ns,
            new_series,
            value,
        })
    }

    /// Every remembered series not measured in this set grows idler; one idle for
    /// `IDLE_INTERVALS` is forgotten. A cumulative instrument also sends each one it keeps.
    fn age(
        &mut self,
        instrument: &Arc<Instrument>,
        memory: &mut InstrumentMemory,
        set: &TableSet,
        points: &mut Vec<Point>,
    ) {
        let cumulative = instrument.kind.cumulative();
        let carried = |key: Box<[u8]>, remembered: &Remembered, overflow: bool| Point {
            instrument: Arc::clone(instrument),
            key,
            overflow,
            start_ns: match instrument.kind {
                Kind::Gauge => 0,
                _ => remembered.start_ns,
            },
            time_ns: set.end_ns,
            new_series: false,
            value: match instrument.kind {
                Kind::Gauge => PointValue::Gauge(remembered.value),
                _ => PointValue::Sum(remembered.value),
            },
        };
        let mut evicted = 0u64;
        let mut freed = 0usize;
        memory.series.retain(|key, remembered| {
            if remembered.measured == set.sequence {
                return true;
            }
            remembered.idle = remembered.idle.saturating_add(1);
            if remembered.idle >= IDLE_INTERVALS {
                evicted = evicted.saturating_add(1);
                freed = freed.saturating_add(key.len().saturating_add(SERIES_OVERHEAD));
                return false;
            }
            if cumulative {
                points.push(carried(key.clone(), remembered, false));
            }
            true
        });
        if let Some(remembered) = memory.overflow.as_mut() {
            if remembered.measured != set.sequence {
                remembered.idle = remembered.idle.saturating_add(1);
                if remembered.idle >= IDLE_INTERVALS {
                    memory.overflow = None;
                } else if cumulative {
                    points.push(carried(Box::default(), remembered, true));
                }
            }
        }
        memory.counts.series_evicted = memory.counts.series_evicted.saturating_add(evicted);
        self.bytes = self.bytes.saturating_sub(freed);
        // `retain` keeps the map's allocation: shrink mostly empty maps so they do not retain
        // their peak storage (on the batcher, never the caller).
        if evicted > 0 && memory.series.capacity() > memory.series.len().saturating_mul(4) {
            memory.series.shrink_to_fit();
        }
    }

    fn recount(&mut self) {
        self.bytes = self
            .instruments
            .values()
            .flat_map(|memory| memory.series.keys())
            .map(|key| key.len().saturating_add(SERIES_OVERHEAD))
            .fold(0usize, usize::saturating_add);
    }
}
