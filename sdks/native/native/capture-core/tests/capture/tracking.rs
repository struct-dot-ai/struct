//! Admission limits and the invocation state machine.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use struct_capture_core::{
    AdmissionRefusal, CleanupObligation, CommitRefusal, CountByteBudget, InvocationId,
    InvocationTable, SafeValue, StartSlots, TerminalOutcome, TrackingLimits, TrackingSnapshot,
};

use crate::support::*;

fn table(max_entries: usize, max_bytes: usize) -> InvocationTable<u32> {
    InvocationTable::new(TrackingLimits {
        max_entries,
        max_bytes,
    })
}

/// What one reservation costs, measured rather than assumed.
fn entry_bytes() -> usize {
    let probe = table(1, 1 << 20);
    let reservation = probe.reserve(0).unwrap();
    let bytes = probe.snapshot().bytes;
    drop(reservation);
    bytes
}

fn admit(
    table: &InvocationTable<u32>,
    slots: StartSlots,
    meta: u32,
    obligation: CleanupObligation,
) -> Result<InvocationId, AdmissionRefusal> {
    let reservation = table.reserve(meta).map_err(|(refusal, _)| refusal)?;
    Ok(reservation.commit(slots, 0, 0, obligation).unwrap())
}

fn admit_plain(table: &InvocationTable<u32>, meta: u32) -> InvocationId {
    admit(table, StartSlots::default(), meta, CleanupObligation::None).unwrap()
}

fn assert_drained(table: &InvocationTable<u32>) {
    let TrackingSnapshot {
        entries,
        bytes,
        active,
        awaiting_cleanup,
        ..
    } = table.snapshot();
    assert_eq!((entries, bytes, active, awaiting_cleanup), (0, 0, 0, 0));
}

#[test]
fn budget_charges_both_limits_or_neither() {
    let mut budget = CountByteBudget::new(2, 100);
    assert_eq!(budget.try_reserve(1, 60), Ok(()));
    assert_eq!(budget.try_reserve(1, 41), Err(AdmissionRefusal::Bytes));
    assert_eq!((budget.count(), budget.bytes()), (1, 60));
    assert_eq!(budget.try_reserve(1, 40), Ok(()));
    assert_eq!((budget.count(), budget.bytes()), (2, 100));
    assert_eq!(budget.try_reserve(1, 0), Err(AdmissionRefusal::Count));
    budget.release(1, 60);
    assert_eq!((budget.count(), budget.bytes()), (1, 40));
    assert_eq!(
        budget.try_reserve(1, usize::MAX),
        Err(AdmissionRefusal::Bytes)
    );
    assert_eq!(
        budget.try_reserve(usize::MAX, 0),
        Err(AdmissionRefusal::Count)
    );
}

#[test]
fn the_agreed_defaults_are_one_thousand_entries_and_four_mib() {
    let limits = TrackingLimits::default();
    assert_eq!(
        (limits.max_entries, limits.max_bytes),
        (1000, 4 * 1024 * 1024)
    );

    let table = InvocationTable::new(limits);
    let ids: Vec<_> = (0..1000u32).map(|meta| admit_plain(&table, meta)).collect();
    assert!(matches!(
        table.reserve(0),
        Err((AdmissionRefusal::Count, _))
    ));
    assert_eq!(table.snapshot().refused_count_total, 1);
    assert_eq!(table.snapshot().admitted_total, 1000);

    // Existing work keeps running, and a finished slot admits new work.
    assert!(matches!(
        table.complete(ids[0]),
        TerminalOutcome::Completed(_)
    ));
    assert!(table.reserve(0).is_ok());
}

#[test]
fn a_refused_start_is_refused_before_reads_and_costs_nothing() {
    let table = table(1, 1 << 20);
    let first = admit_plain(&table, 1);
    let before = table.snapshot();
    assert!(matches!(
        table.reserve(0),
        Err((AdmissionRefusal::Count, _))
    ));
    let after = table.snapshot();
    assert_eq!(after.entries, before.entries);
    assert_eq!(after.bytes, before.bytes);
    assert!(matches!(
        table.complete(first),
        TerminalOutcome::Completed(_)
    ));
    assert_drained(&table);
}

#[test]
fn a_byte_limit_can_refuse_before_the_entry_limit() {
    let entry = entry_bytes();
    // Room for two empty entries by count but only one by bytes.
    let table = table(2, entry);
    let first = admit_plain(&table, 1);
    assert!(matches!(
        table.reserve(0),
        Err((AdmissionRefusal::Bytes, _))
    ));
    assert_eq!(table.snapshot().refused_bytes_total, 1);
    assert!(matches!(
        table.complete(first),
        TerminalOutcome::Completed(_)
    ));
    assert_drained(&table);
}

#[test]
fn saved_values_are_charged_at_commit_and_refusal_frees_the_slot() {
    let entry = entry_bytes();
    let values = slots_holding_string(&"x".repeat(100));
    let value_bytes = values.owned_bytes();
    assert!(value_bytes >= 100);

    // Exactly enough.
    let fits = table(1, entry + value_bytes);
    let id = admit(&fits, values.clone(), 1, CleanupObligation::None).unwrap();
    assert_eq!(fits.snapshot().bytes, entry + value_bytes);
    assert!(matches!(fits.complete(id), TerminalOutcome::Completed(_)));
    assert_drained(&fits);

    // One byte short: the metadata comes back and nothing stays charged.
    let short = table(1, entry + value_bytes - 1);
    let reservation = short.reserve(7).unwrap();
    let (refusal, meta) = reservation
        .commit(values, 0, 0, CleanupObligation::None)
        .unwrap_err();
    assert_eq!((refusal, meta), (CommitRefusal::Bytes, Some(7)));
    assert_drained(&short);
    assert_eq!(short.snapshot().refused_bytes_total, 1);
    assert_eq!(short.snapshot().admitted_total, 0);
}

#[test]
fn metadata_bytes_are_charged_until_the_slot_is_free() {
    let entry = entry_bytes();
    let table = table(1, 1 << 20);
    let id = table
        .reserve(1)
        .unwrap()
        .commit(
            StartSlots::default(),
            50,
            0,
            CleanupObligation::ContextRestore,
        )
        .unwrap();
    assert_eq!(table.snapshot().bytes, entry + 50);
    table.stop_where(|_| true);
    assert_eq!(table.snapshot().bytes, entry + 50);
    table.finish_cleanup(id).unwrap();
    assert_drained(&table);
}

#[test]
fn dropping_a_reservation_returns_the_slot() {
    let table = table(1, 1 << 20);
    drop(table.reserve(0).unwrap());
    assert_drained(&table);
    assert_eq!(table.snapshot().admitted_total, 0);
    assert!(table.reserve(0).is_ok());
}

#[test]
fn a_terminal_that_commits_first_keeps_its_evidence_and_a_later_stop_finds_nothing() {
    let table = table(2, 1 << 20);
    let id = table
        .reserve(1)
        .unwrap()
        .commit(slots_holding(7), 0, 123, CleanupObligation::ContextRestore)
        .unwrap();
    let TerminalOutcome::Completed(completed) = table.complete(id) else {
        panic!("expected the terminal to win");
    };
    assert_eq!(completed.meta, 1);
    assert_eq!(completed.started_ns, 123);
    assert_eq!(
        completed.slots.get(0).unwrap().value(),
        Some(&SafeValue::Int(7))
    );
    assert!(table.stop_where(|_| true).is_empty());
    assert_drained(&table);
}

#[test]
fn a_stop_that_commits_first_closes_incomplete_and_the_terminal_gets_no_evidence() {
    let table = table(2, 1 << 20);
    let id = admit(
        &table,
        slots_holding(7),
        1,
        CleanupObligation::ContextRestore,
    )
    .unwrap();
    let stopped = table.stop_where(|_| true);
    assert_eq!(stopped.len(), 1);
    assert!(stopped[0].cleanup_retained);
    assert_eq!(stopped[0].id, id);

    let TerminalOutcome::StoppedFirst(meta) = table.complete(id) else {
        panic!("expected the stop to win");
    };
    assert_eq!(meta, 1);
    assert_drained(&table);
}

#[test]
fn stop_frees_saved_values_at_once_and_the_slot_only_when_cleanup_is_done() {
    let entry = entry_bytes();
    let table = table(2, 1 << 20);
    let id = admit(
        &table,
        slots_holding_string(&"x".repeat(1000)),
        1,
        CleanupObligation::ContextRestore,
    )
    .unwrap();
    assert!(table.snapshot().bytes >= entry + 1000);

    table.stop_where(|_| true);
    let held = table.snapshot();
    assert_eq!(held.bytes, entry, "saved values are gone");
    assert_eq!(
        (held.entries, held.active, held.awaiting_cleanup),
        (1, 0, 1)
    );

    assert_eq!(table.finish_cleanup(id), Some(1));
    assert_drained(&table);
    assert_eq!(table.finish_cleanup(id), None, "released exactly once");
    assert_drained(&table);
}

#[test]
fn a_stop_with_no_cleanup_obligation_frees_the_slot_immediately() {
    let table = table(1, 1 << 20);
    let id = admit_plain(&table, 1);
    let stopped = table.stop_where(|_| true);
    assert_eq!(stopped.len(), 1);
    assert!(!stopped[0].cleanup_retained);
    assert_drained(&table);
    assert!(matches!(table.complete(id), TerminalOutcome::Stale));
    assert_eq!(table.finish_cleanup(id), None);
}

#[test]
fn repeated_stop_and_re_enable_cannot_build_up_uncounted_state() {
    let table = table(1000, 1 << 24);
    let ids: Vec<_> = (0..1000)
        .map(|meta| {
            admit(
                &table,
                StartSlots::default(),
                meta,
                CleanupObligation::ContextRestore,
            )
            .unwrap()
        })
        .collect();
    table.stop_where(|_| true);
    // Re-enabling admits nothing on top: all thousand still need context cleanup.
    assert!(matches!(
        table.reserve(0),
        Err((AdmissionRefusal::Count, _))
    ));
    assert_eq!(table.snapshot().entries, 1000);
    // A second stop has nothing active to close and frees nothing.
    assert!(table.stop_where(|_| true).is_empty());
    assert_eq!(table.snapshot().awaiting_cleanup, 1000);

    assert_eq!(table.finish_cleanup(ids[0]), Some(0));
    assert!(table.reserve(0).is_ok());
}

#[test]
fn stop_only_touches_matching_owners() {
    let table = table(4, 1 << 20);
    let baseline = admit_plain(&table, 1);
    let overlay = admit_plain(&table, 2);
    let stopped = table.stop_where(|meta| *meta == 2);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].id, overlay);
    assert!(matches!(
        table.complete(baseline),
        TerminalOutcome::Completed(_)
    ));
    assert_drained(&table);
}

#[test]
fn a_stale_handle_cannot_reach_a_reused_slot() {
    let table = table(1, 1 << 20);
    let old = admit_plain(&table, 1);
    assert!(matches!(table.complete(old), TerminalOutcome::Completed(_)));
    let new = admit_plain(&table, 2);
    assert_ne!(old, new);
    assert_ne!(old.serial(), new.serial());

    assert!(matches!(table.complete(old), TerminalOutcome::Stale));
    assert_eq!(table.abandon(old), None);
    assert_eq!(table.finish_cleanup(old), None);
    assert!(matches!(table.complete(new), TerminalOutcome::Completed(c) if c.meta == 2));
    assert_drained(&table);
}

#[test]
fn abandoning_frees_the_slot_and_produces_no_evidence() {
    let table = table(2, 1 << 20);
    let active = admit(
        &table,
        slots_holding(1),
        1,
        CleanupObligation::ContextRestore,
    )
    .unwrap();
    assert_eq!(table.abandon(active), Some(1));
    assert_drained(&table);

    let stopped = admit(
        &table,
        slots_holding(1),
        2,
        CleanupObligation::ContextRestore,
    )
    .unwrap();
    table.stop_where(|_| true);
    assert_eq!(table.abandon(stopped), Some(2));
    assert_drained(&table);
    assert_eq!(table.abandon(stopped), None);
}

#[test]
fn finish_cleanup_leaves_active_invocations_alone() {
    let table = table(1, 1 << 20);
    let id = admit(
        &table,
        slots_holding(1),
        1,
        CleanupObligation::ContextRestore,
    )
    .unwrap();
    assert_eq!(table.finish_cleanup(id), None);
    assert!(matches!(table.complete(id), TerminalOutcome::Completed(_)));
}

/// Runs every sequence of operations up to `DEPTH` against a reference model. It proves the
/// count and bytes are right after every step, so nothing can be released twice or leaked.
#[test]
fn every_operation_sequence_keeps_count_and_bytes_exact() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        AdmitPlain,
        AdmitRetained,
        Reserve,
        StopDuringReservation,
        Complete(usize),
        Stop,
        FinishCleanup(usize),
        Abandon(usize),
    }
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Active { retained: bool },
        Awaiting,
        Gone,
    }

    const DEPTH: usize = 5;
    const MAX_ENTRIES: usize = 2;
    const META_BYTES: usize = 8;

    let entry = entry_bytes();
    let saved = slots_holding_string("abcd");
    let value_bytes = saved.owned_bytes();

    let ops: Vec<Op> = {
        let mut ops = vec![
            Op::AdmitPlain,
            Op::AdmitRetained,
            Op::Reserve,
            Op::StopDuringReservation,
            Op::Stop,
        ];
        for k in 0..3 {
            ops.extend([Op::Complete(k), Op::FinishCleanup(k), Op::Abandon(k)]);
        }
        ops
    };

    fn run_sequence(sequence: &[Op], entry: usize, saved: &StartSlots, value_bytes: usize) {
        let table = table(MAX_ENTRIES, 1 << 20);
        let mut ids: Vec<(InvocationId, State)> = Vec::new();
        for op in sequence {
            let live = ids.iter().filter(|(_, s)| *s != State::Gone).count();
            match *op {
                Op::AdmitPlain | Op::AdmitRetained => {
                    let retained = matches!(op, Op::AdmitRetained);
                    let obligation = if retained {
                        CleanupObligation::ContextRestore
                    } else {
                        CleanupObligation::None
                    };
                    match table.reserve(0) {
                        Err((refusal, _)) => {
                            assert!(live >= MAX_ENTRIES, "{sequence:?}");
                            assert_eq!(refusal, AdmissionRefusal::Count, "{sequence:?}");
                        }
                        Ok(reservation) => {
                            assert!(live < MAX_ENTRIES, "{sequence:?}");
                            let id = reservation
                                .commit(saved.clone(), META_BYTES, 0, obligation)
                                .unwrap();
                            ids.push((id, State::Active { retained }));
                        }
                    }
                }
                Op::Reserve => {
                    // Held and dropped within one step, so it leaves no trace.
                    let result = table.reserve(0);
                    assert_eq!(result.is_ok(), live < MAX_ENTRIES, "{sequence:?}");
                }
                Op::StopDuringReservation => {
                    if let Ok(reservation) = table.reserve(0) {
                        let stopped = table.stop_where(|_| true);
                        for item in &stopped {
                            let entry = ids.iter_mut().find(|(id, _)| *id == item.id).unwrap();
                            let State::Active { retained } = entry.1 else {
                                panic!("stopped twice: {sequence:?}");
                            };
                            entry.1 = if retained {
                                State::Awaiting
                            } else {
                                State::Gone
                            };
                        }
                        let refused = reservation.commit(
                            saved.clone(),
                            META_BYTES,
                            0,
                            CleanupObligation::None,
                        );
                        assert!(
                            matches!(refused, Err((CommitRefusal::Stopped, Some(0)))),
                            "{sequence:?}"
                        );
                    }
                }
                Op::Stop => {
                    let stopped = table.stop_where(|_| true);
                    let expected = ids
                        .iter()
                        .filter(|(_, s)| matches!(s, State::Active { .. }))
                        .count();
                    assert_eq!(stopped.len(), expected, "{sequence:?}");
                    for item in &stopped {
                        let entry = ids.iter_mut().find(|(id, _)| *id == item.id).unwrap();
                        let State::Active { retained } = entry.1 else {
                            panic!("stopped twice: {sequence:?}");
                        };
                        assert_eq!(item.cleanup_retained, retained);
                        entry.1 = if retained {
                            State::Awaiting
                        } else {
                            State::Gone
                        };
                    }
                }
                Op::Complete(k) => {
                    if let Some((id, state)) = ids.get_mut(k) {
                        let outcome = table.complete(*id);
                        match *state {
                            State::Active { .. } => {
                                assert!(
                                    matches!(outcome, TerminalOutcome::Completed(_)),
                                    "{sequence:?}"
                                );
                            }
                            State::Awaiting => assert!(
                                matches!(outcome, TerminalOutcome::StoppedFirst(_)),
                                "{sequence:?}"
                            ),
                            State::Gone => {
                                assert!(matches!(outcome, TerminalOutcome::Stale), "{sequence:?}");
                            }
                        }
                        *state = State::Gone;
                    }
                }
                Op::FinishCleanup(k) => {
                    if let Some((id, state)) = ids.get_mut(k) {
                        let outcome = table.finish_cleanup(*id);
                        assert_eq!(outcome.is_some(), *state == State::Awaiting, "{sequence:?}");
                        if *state == State::Awaiting {
                            *state = State::Gone;
                        }
                    }
                }
                Op::Abandon(k) => {
                    if let Some((id, state)) = ids.get_mut(k) {
                        let outcome = table.abandon(*id);
                        assert_eq!(outcome.is_some(), *state != State::Gone, "{sequence:?}");
                        *state = State::Gone;
                    }
                }
            }

            let active = ids
                .iter()
                .filter(|(_, s)| matches!(s, State::Active { .. }))
                .count();
            let awaiting = ids.iter().filter(|(_, s)| *s == State::Awaiting).count();
            let snapshot = table.snapshot();
            assert_eq!(snapshot.active, active, "{sequence:?}");
            assert_eq!(snapshot.awaiting_cleanup, awaiting, "{sequence:?}");
            assert_eq!(snapshot.entries, active + awaiting, "{sequence:?}");
            assert_eq!(
                snapshot.bytes,
                (active + awaiting) * (entry + META_BYTES) + active * value_bytes,
                "{sequence:?}"
            );
        }
    }

    fn enumerate(
        ops: &[Op],
        prefix: &mut Vec<Op>,
        entry: usize,
        saved: &StartSlots,
        value_bytes: usize,
        count: &mut usize,
    ) {
        if !prefix.is_empty() {
            *count += 1;
            run_sequence(prefix, entry, saved, value_bytes);
        }
        if prefix.len() == DEPTH {
            return;
        }
        for op in ops {
            prefix.push(*op);
            enumerate(ops, prefix, entry, saved, value_bytes, count);
            prefix.pop();
        }
    }

    let mut count = 0;
    enumerate(
        &ops,
        &mut Vec::new(),
        entry,
        &saved,
        value_bytes,
        &mut count,
    );
    assert!(count > 100_000, "ran only {count} sequences");
}

#[test]
fn concurrent_admission_never_over_admits_and_returns_everything() {
    const THREADS: u32 = 8;
    const ROUNDS: u32 = 2_000;
    const MAX: usize = 16;

    let table = Arc::new(table(MAX, 1 << 24));
    let workers: Vec<_> = (0..THREADS)
        .map(|thread| {
            let table = Arc::clone(&table);
            std::thread::spawn(move || {
                let mut admitted = 0u64;
                for round in 0..ROUNDS {
                    let obligation = if round % 3 == 0 {
                        CleanupObligation::ContextRestore
                    } else {
                        CleanupObligation::None
                    };
                    match admit(&table, slots_holding(i64::from(round)), thread, obligation) {
                        Ok(id) => {
                            admitted += 1;
                            assert!(table.snapshot().entries <= MAX);
                            if round % 5 == 0 {
                                table.stop_where(|meta| *meta == thread);
                            }
                            match table.complete(id) {
                                TerminalOutcome::Completed(done) => {
                                    assert_eq!(
                                        done.slots.get(0).unwrap().value(),
                                        Some(&SafeValue::Int(i64::from(round)))
                                    );
                                }
                                TerminalOutcome::StoppedFirst(_) | TerminalOutcome::Stale => {}
                            }
                        }
                        Err(AdmissionRefusal::Count) => {}
                        Err(AdmissionRefusal::Bytes) => panic!("byte limit is out of reach"),
                    }
                }
                admitted
            })
        })
        .collect();
    let admitted: u64 = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .sum();
    let snapshot = table.snapshot();
    assert_eq!(snapshot.admitted_total, admitted);
    assert_drained(&table);
    assert!(admitted > 0);
}

#[test]
fn a_stop_reaches_a_start_that_holds_a_reservation_but_has_not_committed() {
    let table = table(4, 1 << 20);
    let overlay_start = table.reserve(2).unwrap();
    let baseline_start = table.reserve(1).unwrap();

    // The start's own callback handles it, when its commit is refused.
    assert!(table.stop_where(|meta| *meta == 2).is_empty());

    let refused = overlay_start
        .commit(slots_holding(1), 0, 0, CleanupObligation::None)
        .unwrap_err();
    assert_eq!(refused, (CommitRefusal::Stopped, Some(2)));
    assert_eq!(table.snapshot().refused_stopped_total, 1);
    assert_eq!(table.snapshot().admitted_total, 0);

    // An unrelated owner's start goes ahead.
    let baseline = baseline_start
        .commit(slots_holding(1), 0, 0, CleanupObligation::None)
        .unwrap();
    assert!(matches!(
        table.complete(baseline),
        TerminalOutcome::Completed(_)
    ));
    assert_drained(&table);

    // A later start for the same owner isn't affected by the earlier stop.
    let again = table.reserve(2).unwrap();
    let id = again
        .commit(StartSlots::default(), 0, 0, CleanupObligation::None)
        .unwrap();
    assert!(matches!(table.complete(id), TerminalOutcome::Completed(_)));
    assert_drained(&table);

    // A stopped reservation that gets dropped instead frees its slot the same way.
    let dropped = table.reserve(2).unwrap();
    assert!(table.stop_where(|_| true).is_empty());
    drop(dropped);
    assert_drained(&table);
}

#[test]
fn a_handle_from_another_table_is_stale() {
    // A table rebuilt after a fork must not honour the parent table's handles.
    let parent = table(1, 1 << 20);
    let old = admit_plain(&parent, 1);
    let child = table(1, 1 << 20);
    let new = admit_plain(&child, 2);
    assert_ne!(old.serial(), new.serial());
    assert!(matches!(child.complete(old), TerminalOutcome::Stale));
    assert!(matches!(child.complete(new), TerminalOutcome::Completed(c) if c.meta == 2));
}

#[test]
fn finished_slots_are_reused_rather_than_allocated_again() {
    let table = table(2, 1 << 20);
    for meta in 0..100 {
        let id = admit_plain(&table, meta);
        assert!(matches!(table.complete(id), TerminalOutcome::Completed(_)));
        drop(table.reserve(meta).unwrap());
        let cleanup = admit(
            &table,
            StartSlots::default(),
            meta,
            CleanupObligation::ContextRestore,
        )
        .unwrap();
        table.stop_where(|_| true);
        assert_eq!(table.finish_cleanup(cleanup), Some(meta));
    }
    assert_eq!(table.snapshot().slots_allocated, 1);
    assert_drained(&table);
}

#[test]
fn a_refused_or_committed_reservation_gives_its_slot_back_exactly_once() {
    // If a commit also released through Drop, the slot would be listed free twice, and the
    // next two invocations would share it: the second would overwrite the first.
    let entry = entry_bytes();
    let table = table(2, 2 * entry);
    let refused =
        table
            .reserve(1)
            .unwrap()
            .commit(slots_holding(1), 1 << 20, 0, CleanupObligation::None);
    assert!(refused.is_err());
    assert_drained(&table);

    let first = admit_plain(&table, 10);
    let second = admit_plain(&table, 20);
    assert!(matches!(table.complete(first), TerminalOutcome::Completed(c) if c.meta == 10));
    assert!(matches!(table.complete(second), TerminalOutcome::Completed(c) if c.meta == 20));
    assert_drained(&table);
    assert_eq!(table.snapshot().slots_allocated, 2);

    let third = admit_plain(&table, 30);
    let fourth = admit_plain(&table, 40);
    assert!(matches!(table.complete(third), TerminalOutcome::Completed(c) if c.meta == 30));
    assert!(matches!(table.complete(fourth), TerminalOutcome::Completed(c) if c.meta == 40));
    assert_eq!(table.snapshot().slots_allocated, 2);
}

/// Metadata whose destructor takes the table's lock, as a Python destructor could by calling
/// back in. Dropping it under the lock would deadlock.
#[derive(Clone)]
struct RelocksOnDrop {
    table: Arc<OnceLock<Arc<InvocationTable<RelocksOnDrop>>>>,
}

impl Drop for RelocksOnDrop {
    fn drop(&mut self) {
        if let Some(table) = self.table.get() {
            let _ = table.snapshot();
        }
    }
}

#[test]
fn metadata_is_never_dropped_under_the_table_lock() {
    let (finished, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let cell = Arc::new(OnceLock::new());
        let table = Arc::new(InvocationTable::new(TrackingLimits::default()));
        assert!(cell.set(Arc::clone(&table)).is_ok());
        let meta = || RelocksOnDrop {
            table: Arc::clone(&cell),
        };
        let admit = |obligation| {
            let reservation = table.reserve(meta()).map_err(|_| "reserve").unwrap();
            reservation
                .commit(StartSlots::default(), 0, 0, obligation)
                .map_err(|_| "commit")
                .unwrap()
        };

        // A dropped reservation.
        drop(table.reserve(meta()).map_err(|_| "reserve").unwrap());

        // A commit refused because a stop came first.
        let reservation = table.reserve(meta()).map_err(|_| "reserve").unwrap();
        table.stop_where(|_| true);
        drop(reservation.commit(StartSlots::default(), 0, 0, CleanupObligation::None));

        // A commit refused for bytes.
        let reservation = table.reserve(meta()).map_err(|_| "reserve").unwrap();
        drop(reservation.commit(
            StartSlots::default(),
            usize::MAX,
            0,
            CleanupObligation::None,
        ));

        // Each way out of the table.
        let id = admit(CleanupObligation::None);
        drop(table.complete(id));
        admit(CleanupObligation::None);
        drop(table.stop_where(|_| true));
        let id = admit(CleanupObligation::ContextRestore);
        drop(table.stop_where(|_| true));
        drop(table.finish_cleanup(id));
        let id = admit(CleanupObligation::ContextRestore);
        drop(table.stop_where(|_| true));
        drop(table.complete(id));
        let id = admit(CleanupObligation::ContextRestore);
        drop(table.abandon(id));

        let snapshot = table.snapshot();
        finished.send((snapshot.entries, snapshot.bytes)).unwrap();
    });
    assert_eq!(wait.recv_timeout(Duration::from_secs(30)), Ok((0, 0)));
}

#[test]
fn a_predicate_that_panics_mid_stop_drops_no_metadata_under_the_lock() {
    let (finished, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let cell = Arc::new(OnceLock::new());
        let table = Arc::new(InvocationTable::new(TrackingLimits::default()));
        assert!(cell.set(Arc::clone(&table)).is_ok());
        let meta = || RelocksOnDrop {
            table: Arc::clone(&cell),
        };
        for _ in 0..2 {
            let reservation = table.reserve(meta()).map_err(|_| "reserve").unwrap();
            reservation
                .commit(StartSlots::default(), 0, 0, CleanupObligation::None)
                .map_err(|_| "commit")
                .unwrap();
        }

        // The first invocation is already in the result when the second panics.
        let mut calls = 0;
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            table.stop_where(|_| {
                calls += 1;
                assert!(calls < 2, "predicate failed");
                true
            })
        }));
        assert!(outcome.is_err());

        // The lock survives, and the first stop still counted.
        finished.send(table.snapshot().entries).unwrap();
    });
    assert_eq!(wait.recv_timeout(Duration::from_secs(30)), Ok(1));
}
