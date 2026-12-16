use std::collections::hash_map::RandomState;
use std::sync::Arc;

use struct_observation_codec::Value;

use super::fold::{Folder, PointValue, IDLE_INTERVALS};
use super::owner::{Metrics, COLLECTION_INTERVAL_NS};
use super::table::{
    decode_key, Added, Instrument, Kind, Num, Overflow, Table, TableSet, TableStorage, SERIES_LIMIT,
};

fn instrument(kind: Kind, tag: u8) -> Arc<Instrument> {
    Arc::new(Instrument {
        kind,
        self_metric: false,
        encoding_id: [tag; 32],
        definition: None,
        masked: Box::new([]),
    })
}

fn set_with(tables: &[(Arc<Instrument>, usize)], arena: usize) -> TableSet {
    let mut set = TableSet::provision(
        7,
        tables.len(),
        arena,
        RandomState::new(),
        crate::generation::current(),
    );
    for (slot, (instrument, series)) in tables.iter().enumerate() {
        let table = Table::new(
            Arc::clone(instrument),
            TableStorage::provision(instrument, *series),
        );
        assert!(set.set_table(slot, Box::new(table)).is_ok());
    }
    set
}

fn add(set: &mut TableSet, slot: usize, key: &[Value<'_>], value: Num) -> Added {
    set.add(slot, key, value, || 1_000)
}

#[test]
fn sums_follow_pythons_arithmetic() {
    let mut overflowed = false;
    assert_eq!(Num::Int(2).add(Num::Int(3), &mut overflowed), Num::Int(5));
    // Integer until the first float, then float in arrival order: 1.0 + 1.0 + 1e16.
    let total = [Num::Float(1.0), Num::Float(1.0), Num::Float(1e16)]
        .into_iter()
        .fold(Num::Int(0), |sum, value| sum.add(value, &mut overflowed));
    assert_eq!(total, Num::Float(10_000_000_000_000_002.0));
    assert!(!overflowed);
    // Leaving 64 bits turns the sum into the float of the exact sum.
    let big = Num::Int(i64::MAX).add(Num::Int(1), &mut overflowed);
    assert!(overflowed);
    assert_eq!(big, Num::Float(9_223_372_036_854_775_808.0));
}

#[test]
fn keys_keep_types_apart_and_zero_signs_together() {
    let counter = instrument(Kind::Counter, 1);
    let mut set = set_with(&[(Arc::clone(&counter), 64)], 4096);
    assert_eq!(
        add(&mut set, 0, &[Value::Bool(true)], Num::Int(1)),
        Added::New
    );
    assert_eq!(add(&mut set, 0, &[Value::Int(1)], Num::Int(1)), Added::New);
    assert_eq!(
        add(&mut set, 0, &[Value::Float(1.0)], Num::Int(1)),
        Added::New
    );
    assert_eq!(
        add(&mut set, 0, &[Value::Float(0.0)], Num::Int(1)),
        Added::New
    );
    assert_eq!(
        add(&mut set, 0, &[Value::Float(-0.0)], Num::Int(1)),
        Added::Existing
    );
    assert_eq!(
        add(
            &mut set,
            0,
            &[Value::Str("a"), Value::Str("bc")],
            Num::Int(1)
        ),
        Added::New
    );
    assert_eq!(
        add(
            &mut set,
            0,
            &[Value::Str("ab"), Value::Str("c")],
            Num::Int(1)
        ),
        Added::New
    );
    assert_eq!(
        add(
            &mut set,
            0,
            &[Value::Str("ab"), Value::Str("c")],
            Num::Int(2)
        ),
        Added::Existing
    );
    let table = set.table(0).expect("table");
    assert_eq!(table.len(), 6);
    let keys: Vec<Vec<String>> = table
        .series()
        .map(|(series, _)| {
            decode_key(set.key_bytes(series).expect("key"))
                .expect("decodes")
                .iter()
                .map(|value| format!("{value:?}"))
                .collect()
        })
        .collect();
    assert_eq!(keys[0], vec!["Bool(true)"]);
    assert_eq!(keys[5], vec!["Str(\"ab\")", "Str(\"c\")"]);
}

#[test]
fn invalid_measurements_add_nothing() {
    let counter = instrument(Kind::Counter, 1);
    let updown = instrument(Kind::UpDownCounter, 2);
    let mut set = set_with(&[(counter, 16), (updown, 16)], 4096);
    assert_eq!(add(&mut set, 0, &[], Num::Int(-1)), Added::Invalid);
    assert_eq!(add(&mut set, 0, &[], Num::Float(f64::NAN)), Added::Invalid);
    assert_eq!(
        add(&mut set, 1, &[], Num::Float(f64::INFINITY)),
        Added::Invalid
    );
    assert_eq!(add(&mut set, 1, &[], Num::Int(-5)), Added::New);
    assert_eq!(add(&mut set, 9, &[], Num::Int(1)), Added::Invalid);
    assert_eq!(set.table(0).expect("table").counts.invalid_measurement, 2);
    assert_eq!(set.table(0).expect("table").len(), 0);
}

#[test]
fn histograms_are_exponential_with_zeros_counted_apart() {
    let histogram = instrument(Kind::Histogram, 3);
    let mut set = set_with(&[(histogram, 16)], 4096);
    for value in [0.0, 1.0, 2.0, 1000.0, 1e6] {
        add(&mut set, 0, &[], Num::Float(value));
    }
    add(&mut set, 0, &[], Num::Int(7));
    let table = set.table(0).expect("table");
    let (series, buckets) = table.series().next().expect("series");
    let buckets = buckets.expect("buckets");
    match series.aggregate {
        super::table::Aggregate::Histogram {
            count,
            sum,
            min,
            max,
            exponential,
        } => {
            assert_eq!(count, 6);
            assert_eq!(sum, Num::Float(1_001_010.0));
            assert_eq!((min, max), (0.0, 1e6));
            assert_eq!(exponential.zero_count, 1);
            // Rescaled from 20 until a millionfold spread fits 160 buckets.
            assert!(exponential.scale < super::exponential::MAX_SCALE);
            assert!(exponential.len <= super::exponential::MAX_SIZE);
            assert_eq!(buckets.iter().sum::<u64>(), 5);
            for value in [1.0, 2.0, 7.0, 1000.0, 1e6] {
                let index = super::exponential::map_to_index(value, exponential.scale);
                let position = usize::try_from(index - exponential.offset).expect("in the window");
                assert!(buckets[position] > 0, "{value} is in its bucket");
            }
        }
        other => panic!("not a histogram: {other:?}"),
    }
}

#[test]
fn a_full_table_or_arena_overflows_and_never_grows() {
    let counter = instrument(Kind::Counter, 1);
    // A new counter starts at 64 slots: room for 32 series.
    let mut set = set_with(&[(Arc::clone(&counter), 0)], 4096);
    for n in 0..32 {
        assert_eq!(add(&mut set, 0, &[Value::Int(n)], Num::Int(1)), Added::New);
    }
    assert_eq!(
        add(&mut set, 0, &[Value::Int(32)], Num::Int(1)),
        Added::Overflowed(Overflow::Unprovisioned)
    );
    assert_eq!(
        add(&mut set, 0, &[Value::Int(0)], Num::Int(1)),
        Added::Existing
    );
    let table = set.table(0).expect("table");
    assert_eq!(table.counts.series_unprovisioned, 1);
    assert_eq!(
        table.overflow().expect("overflow").0.aggregate,
        super::table::Aggregate::Sum(Num::Int(1))
    );

    // An arena with room for one key.
    let mut small = set_with(&[(counter, 64)], 9);
    assert_eq!(
        add(&mut small, 0, &[Value::Int(1)], Num::Int(1)),
        Added::New
    );
    assert_eq!(
        add(&mut small, 0, &[Value::Int(2)], Num::Int(1)),
        Added::Overflowed(Overflow::Unprovisioned)
    );
}

#[test]
fn the_series_limit_sends_the_rest_to_overflow() {
    let counter = instrument(Kind::Counter, 1);
    let mut set = set_with(&[(counter, SERIES_LIMIT)], 1 << 20);
    for n in 0..SERIES_LIMIT {
        let key = [Value::Int(i64::try_from(n).expect("small"))];
        assert_eq!(add(&mut set, 0, &key, Num::Int(1)), Added::New);
    }
    assert_eq!(
        add(&mut set, 0, &[Value::Int(-1)], Num::Int(1)),
        Added::Overflowed(Overflow::Limit)
    );
    assert_eq!(set.table(0).expect("table").counts.series_limit, 1);
}

#[test]
fn growth_keeps_every_series_and_its_buckets() {
    let histogram = instrument(Kind::Histogram, 3);
    let mut set = set_with(&[(Arc::clone(&histogram), 0)], 1 << 16);
    for n in 0..8 {
        add(&mut set, 0, &[Value::Int(n)], Num::Int(n));
    }
    let table = set.table_mut(0).expect("table");
    let old = table
        .grow(TableStorage::provision(&histogram, 100))
        .expect("larger storage installs");
    assert_eq!(table.slots(), 256);
    // Not larger: refused and handed back.
    assert!(table.grow(TableStorage::provision(&histogram, 0)).is_err());
    drop(old);
    for n in 0..8 {
        assert_eq!(
            add(&mut set, 0, &[Value::Int(n)], Num::Int(n)),
            Added::Existing
        );
    }
    assert_eq!(add(&mut set, 0, &[Value::Int(99)], Num::Int(1)), Added::New);
    let table = set.table(0).expect("table");
    // Every non-zero value is in a bucket; the two zeros are in their series' zero count.
    let total: u64 = table
        .series()
        .map(|(_, buckets)| buckets.expect("buckets").iter().sum::<u64>())
        .sum();
    assert_eq!(total, 15);
}

fn metrics_with(instruments: &[Arc<Instrument>]) -> Metrics {
    let metrics = Metrics::new(crate::generation::current(), 1_000, 1);
    for (slot, instrument) in instruments.iter().enumerate() {
        // SAFETY: tests run single-threaded with respect to these tables.
        assert!(unsafe { metrics.install(slot, Arc::clone(instrument)) });
    }
    metrics
}

#[test]
fn the_swap_needs_a_spare_and_an_empty_handoff() {
    let counter = instrument(Kind::Counter, 1);
    let metrics = metrics_with(&[counter]);
    // SAFETY: as above.
    unsafe {
        assert_eq!(metrics.add(0, &[], Num::Int(3), || 5), Added::New);
        // No spare yet: skipped.
        let tick = metrics.tick(2_000, COLLECTION_INTERVAL_NS + 1, false);
        assert!(!tick.swapped);
        assert_eq!(metrics.collection().skipped, 1);
    }
    metrics.provision();
    // SAFETY: as above.
    unsafe {
        let tick = metrics.tick(3_000, COLLECTION_INTERVAL_NS + 2, false);
        assert!(tick.swapped);
        assert!(metrics.last_swap().is_some());
        // The new active set has the instrument's table: adds land in it.
        assert_eq!(metrics.add(0, &[], Num::Int(4), || 6), Added::New);
    }
    metrics.provision();
    // SAFETY: as above. The handoff still holds the first set: skipped.
    unsafe {
        assert!(
            !metrics
                .tick(4_000, 3 * COLLECTION_INTERVAL_NS, false)
                .swapped
        );
    }
    let collected = metrics.take_collected().expect("a collected set");
    assert_eq!(collected.sequence, 1);
    assert_eq!(collected.end_ns, 3_000);
    let table = collected.table(0).expect("table");
    assert_eq!(
        table.series().next().expect("series").0.aggregate,
        super::table::Aggregate::Sum(Num::Int(3))
    );
    metrics.give_back(*collected);
    // SAFETY: as above.
    unsafe {
        assert!(
            metrics
                .tick(5_000, 4 * COLLECTION_INTERVAL_NS, true)
                .swapped
        );
    }
    assert_eq!(metrics.take_collected().expect("second").sequence, 2);
}

#[test]
fn growth_is_prepared_by_the_keeper_and_installed_by_the_controller() {
    let counter = instrument(Kind::Counter, 1);
    let metrics = metrics_with(&[Arc::clone(&counter)]);
    // SAFETY: tests are single-threaded.
    unsafe {
        for n in 0..17 {
            assert_eq!(
                metrics.add(0, &[Value::Int(n)], Num::Int(1), || 1),
                Added::New
            );
        }
        // 17 of 64 slots: past a quarter, so the controller asks.
        assert!(metrics.tick(1_000, 2, false).asked);
    }
    assert!(metrics.wants_keeper());
    metrics.provision();
    // SAFETY: as above.
    unsafe {
        metrics.tick(1_000, 3, false);
        assert_eq!(metrics.collection().growth_installed, 1);
        for n in 0..17 {
            assert_eq!(
                metrics.add(0, &[Value::Int(n)], Num::Int(1), || 1),
                Added::Existing
            );
        }
        for n in 17..48 {
            assert_eq!(
                metrics.add(0, &[Value::Int(n)], Num::Int(1), || 1),
                Added::New
            );
        }
    }
}

#[test]
fn growth_for_a_set_no_longer_active_is_discarded() {
    let counter = instrument(Kind::Counter, 1);
    let metrics = metrics_with(&[counter]);
    metrics.provision();
    // SAFETY: tests are single-threaded. The swap happens before the keeper prepares the growth
    // asked for the old set.
    unsafe {
        // Past a quarter of a new counter's 64 slots.
        for n in 0..17 {
            metrics.add(0, &[Value::Int(n)], Num::Int(1), || 1);
        }
        assert!(metrics.tick(1_000, 2, false).asked);
        assert!(
            metrics
                .tick(2_000, COLLECTION_INTERVAL_NS + 2, true)
                .swapped
        );
    }
    metrics.provision();
    // SAFETY: as above.
    unsafe {
        metrics.tick(3_000, COLLECTION_INTERVAL_NS + 3, false);
        let collection = metrics.collection();
        assert_eq!(collection.growth_installed, 0);
        assert_eq!(collection.growth_discarded, 1);
    }
}

#[test]
fn a_removed_instrument_is_sent_once_more_then_leaves_the_tables() {
    let counter = instrument(Kind::Counter, 1);
    let metrics = metrics_with(&[counter]);
    metrics.provision();
    // SAFETY: tests are single-threaded.
    unsafe {
        assert_eq!(metrics.add(0, &[], Num::Int(1), || 1), Added::New);
        metrics.remove(0);
        assert!(
            metrics
                .tick(2_000, COLLECTION_INTERVAL_NS + 2, false)
                .swapped
        );
    }
    // The interval it gathered before it was removed is handed over.
    let collected = metrics.take_collected().expect("collected");
    assert!(collected.table(0).is_some());
    metrics.give_back(*collected);
    metrics.provision();
    // SAFETY: as above.
    unsafe {
        assert_eq!(metrics.add(0, &[], Num::Int(1), || 1), Added::Invalid);
        assert!(
            metrics
                .tick(3_000, 3 * COLLECTION_INTERVAL_NS, false)
                .swapped
        );
    }
    assert!(metrics
        .take_collected()
        .expect("collected")
        .table(0)
        .is_none());
}

#[test]
fn an_instrument_removed_and_registered_again_before_the_swap_keeps_one_table() {
    let gauge = instrument(Kind::Gauge, 4);
    let metrics = metrics_with(&[Arc::clone(&gauge)]);
    metrics.provision();
    // SAFETY: tests are single-threaded.
    unsafe {
        assert_eq!(metrics.add(0, &[], Num::Int(1), || 1), Added::New);
        metrics.remove(0);
        // Back before the swap: the same slot and active table, its interval kept.
        assert!(metrics.revive(0, Arc::clone(&gauge)));
        assert_eq!(metrics.add(0, &[], Num::Int(2), || 1), Added::Existing);
        // Another encoding is never revived into that slot.
        assert!(!metrics.revive(0, instrument(Kind::Gauge, 5)));
        assert!(
            metrics
                .tick(2_000, COLLECTION_INTERVAL_NS + 2, false)
                .swapped
        );
    }
    let collected = metrics.take_collected().expect("collected");
    let mut folder = Folder::default();
    let points = folder.fold(&collected);
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].value, PointValue::Gauge(Num::Int(2)));
}

fn collected(set: &mut TableSet, sequence: u64, start: u64, end: u64) {
    set.sequence = sequence;
    set.start_ns = start;
    set.end_ns = end;
}

#[test]
fn delta_points_start_at_the_first_measurement_then_the_previous_collection() {
    let counter = instrument(Kind::Counter, 1);
    let mut folder = Folder::default();
    let mut set = set_with(&[(Arc::clone(&counter), 16)], 4096);
    set.add(0, &[Value::Int(1)], Num::Int(2), || 150);
    collected(&mut set, 1, 100, 200);
    let points = folder.fold(&set);
    assert_eq!(points.len(), 1);
    assert_eq!((points[0].start_ns, points[0].time_ns), (150, 200));
    assert!(points[0].new_series);
    set.clear();
    // Nothing measured: no delta point.
    collected(&mut set, 2, 200, 300);
    assert!(folder.fold(&set).is_empty());
    set.clear();
    set.add(0, &[Value::Int(1)], Num::Int(5), || 350);
    collected(&mut set, 3, 300, 400);
    let points = folder.fold(&set);
    assert_eq!((points[0].start_ns, points[0].time_ns), (300, 400));
    assert_eq!(points[0].value, PointValue::Sum(Num::Int(5)));
    assert!(!points[0].new_series);
}

#[test]
fn cumulative_series_carry_and_are_evicted_when_idle() {
    let updown = instrument(Kind::UpDownCounter, 2);
    let gauge = instrument(Kind::Gauge, 4);
    let mut folder = Folder::default();
    let mut set = set_with(&[(updown, 16), (gauge, 16)], 4096);
    set.add(0, &[], Num::Int(5), || 150);
    set.add(1, &[], Num::Float(2.5), || 150);
    collected(&mut set, 1, 100, 200);
    let points = folder.fold(&set);
    assert_eq!(points.len(), 2);
    set.clear();
    set.add(0, &[], Num::Int(-2), || 250);
    collected(&mut set, 2, 200, 300);
    let points = folder.fold(&set);
    let sum = points
        .iter()
        .find(|p| p.instrument.kind == Kind::UpDownCounter)
        .expect("sum");
    assert_eq!(sum.value, PointValue::Sum(Num::Int(3)));
    assert_eq!(sum.start_ns, 150);
    let last = points
        .iter()
        .find(|p| p.instrument.kind == Kind::Gauge)
        .expect("gauge");
    assert_eq!(last.value, PointValue::Gauge(Num::Float(2.5)));
    assert_eq!(last.start_ns, 0);
    // Idle from here: carried until IDLE_INTERVALS folds pass without a measurement.
    let mut sequence = 3;
    let mut carried = 0;
    loop {
        set.clear();
        collected(&mut set, sequence, sequence * 100, sequence * 100 + 100);
        let points = folder.fold(&set);
        if points.is_empty() {
            break;
        }
        carried += 1;
        sequence += 1;
    }
    assert_eq!(carried, IDLE_INTERVALS - 1);
    let counts = folder.take_counts();
    assert!(counts.iter().all(|(_, counts)| counts.series_evicted >= 1));
    assert_eq!(folder.bytes(), 0);
    // Back after eviction: a new interval from zero.
    set.clear();
    set.add(0, &[], Num::Int(1), || 9_999);
    collected(&mut set, sequence + 1, 9_000, 10_000);
    let points = folder.fold(&set);
    assert_eq!(points[0].value, PointValue::Sum(Num::Int(1)));
    assert_eq!(points[0].start_ns, 9_999);
    assert!(points[0].new_series);
}

#[test]
fn every_overflow_contribution_is_one_point() {
    let counter = instrument(Kind::Counter, 1);
    let mut folder = Folder::default();
    // A new counter has room for 32 series: the last two go to the overflow series.
    let mut set = set_with(&[(Arc::clone(&counter), 0)], 4096);
    for n in 0..34 {
        set.add(0, &[Value::Int(n)], Num::Int(1), || 150);
    }
    collected(&mut set, 1, 100, 200);
    let points = folder.fold(&set);
    let overflow: Vec<_> = points.iter().filter(|p| p.overflow).collect();
    assert_eq!(overflow.len(), 1);
    assert_eq!(overflow[0].value, PointValue::Sum(Num::Int(2)));
    assert_eq!(points.len(), 33);
}

#[test]
fn an_instrument_leaving_the_plan_drops_its_memory() {
    let updown = instrument(Kind::UpDownCounter, 2);
    let mut folder = Folder::default();
    let mut set = set_with(&[(Arc::clone(&updown), 16)], 4096);
    set.add(0, &[Value::Str("x")], Num::Int(5), || 150);
    collected(&mut set, 1, 100, 200);
    assert_eq!(folder.fold(&set).len(), 1);
    assert!(folder.bytes() > 0);
    let empty = TableSet::provision(8, 1, 4096, RandomState::new(), crate::generation::current());
    assert!(folder.fold(&empty).is_empty());
    assert_eq!(folder.bytes(), 0);
}

#[test]
fn a_gauge_overflow_point_keeps_the_value_measured_last() {
    let gauge = instrument(Kind::Gauge, 4);
    let mut folder = Folder::default();
    let mut set = set_with(&[(Arc::clone(&gauge), 2_000)], 1 << 16);
    for n in 0..2_000 {
        set.add(0, &[Value::Int(n)], Num::Int(0), || 150);
    }
    collected(&mut set, 1, 100, 200);
    folder.fold(&set);
    // The memory is full: both new series go to the overflow series, measured A, B, then A.
    set.clear();
    set.add(0, &[Value::Int(5_000)], Num::Int(1), || 250);
    set.add(0, &[Value::Int(5_001)], Num::Int(2), || 250);
    set.add(0, &[Value::Int(5_000)], Num::Int(3), || 250);
    collected(&mut set, 2, 200, 300);
    let points = folder.fold(&set);
    let overflow: Vec<_> = points.iter().filter(|p| p.overflow).collect();
    assert_eq!(overflow.len(), 1);
    assert_eq!(overflow[0].value, PointValue::Gauge(Num::Int(3)));
}

#[test]
fn self_metrics_reserve_space_but_only_capture_tables_prefault_the_arena() {
    let mut builtin = instrument(Kind::Counter, 1);
    Arc::get_mut(&mut builtin).expect("sole owner").self_metric = true;
    let mut set = set_with(&[(Arc::clone(&builtin), 0), (builtin, 0)], 1 << 20);
    assert_eq!(set.arena().capacity(), 1 << 20);
    set.ensure_arena(2 << 20);
    assert!(!set.arena().prefaulted);
    let key = [Value::Str("queue_full")];
    assert_eq!(add(&mut set, 0, &key, Num::Int(1)), Added::New);
    let used = set.arena().used();
    // Adding the first user metric must preserve all existing keys.
    let counter = instrument(Kind::Counter, 2);
    let table = Table::new(Arc::clone(&counter), TableStorage::provision(&counter, 0));
    assert!(set.set_table(1, Box::new(table)).is_ok());
    assert!(set.arena().prefaulted);
    assert_eq!(set.arena().used(), used);
    assert_eq!(add(&mut set, 0, &key, Num::Int(2)), Added::Existing);
    assert_eq!(add(&mut set, 1, &key, Num::Int(1)), Added::New);
    set.clear();
    set.ensure_arena(4 << 20);
    assert!(set.arena().prefaulted);
}
