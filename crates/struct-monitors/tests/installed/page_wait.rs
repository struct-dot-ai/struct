//! A recovery that closes a paging firing first waits while that firing's page
//! is unattempted or being sent (`MonitorStore::page_pending`), at most until the host's bound
//! (`Host::page_wait_until`). The dispatcher reads the firing once, as a page's attempt begins, and a
//! page whose firing has closed by then goes out as one recovered breach with no all-clear after it.
//! The write phase's try is given up before anything of the close is written, the
//! check waits holding neither its write slot nor the write guard, reads its lifecycle
//! again, and the write phase is tried again. Past the bound the recovery commits anyway and says so
//! once; a check that reaches it past the bound with the page never read (its query outlasted the
//! bound) first reads the page once, within 1 s, a second its recovering groups' reads share, and
//! says so only when it is pending or could not be read. Without a bound,
//! nothing waits and nothing more is read.

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use struct_monitors::check_runner::{CheckConfig, CheckOutcome, CheckRunner};
use struct_monitors::monitor_activities::CheckFailure;
use struct_monitors::monitor_evaluation_service::PAST_BOUND_PAGE_READ_SECONDS;
use struct_monitors::signals::MONITOR_FIRINGS_TOTAL;
use struct_monitors::store::CheckLifecycle;
use struct_monitors_test_store::{set, Cell, MemoryStore};
use support::interleave::Interleaved;
use support::texts::unsent_line;
use support::*;

const DUE: &str = "2026-10-02T12:00:00Z";

/// A monitor whose first check paged (its page row pending, never claimed), its next point answered
/// `next`; the host bounds a page wait at `bound` seconds from now, or not at all.
fn paged(next: f64, bound: Option<f64>) -> (World, Journal) {
    let world = World::new(
        MonitorSpec::default(),
        DUE,
        vec![Answer::Value(Some(25.0)), Answer::Value(Some(next))],
    );
    assert_eq!(world.check().outcome, "completed");
    assert_eq!(world.state(), "firing");
    assert_eq!(
        rows(&world),
        vec![("DISPATCH_FIRING".into(), "pending".into(), 0)]
    );
    let journal = journaled(&world, bound);
    (world, journal)
}

/// From now on the host journals, and bounds a page wait at `bound` seconds from now, or not at all.
fn journaled(world: &World, bound: Option<f64>) -> Journal {
    let journal: Journal = Arc::new(Mutex::new(Vec::new()));
    world.host.journal_into(&journal);
    let now = *world.host.monotonic.lock().unwrap();
    *world.host.page_wait_until.lock().unwrap() = bound.map(|seconds| now + seconds);
    journal
}

/// The monitor's next point, checked through `store`; the rows it hands over go to `handed`.
fn next_check(
    world: &World,
    store: &Interleaved<'_, MemoryStore>,
    handed: &Mutex<Vec<String>>,
) -> Result<CheckOutcome, CheckFailure> {
    let hand_over = |_: &str, ids: &[String]| handed.lock().unwrap().extend(ids.iter().cloned());
    world.check_on(store, plus(due(world), 150), &hand_over)
}

fn due(world: &World) -> struct_ql::Timestamp {
    world
        .monitor()
        .map(|monitor| cells(&monitor, "next_eval_at").time().unwrap())
        .unwrap()
}

/// The delivery rows: action, status, attempts.
fn rows(world: &World) -> Vec<(String, String, i64)> {
    world
        .deliveries()
        .iter()
        .map(|row| {
            (
                cells(row, "action").text().unwrap().to_string(),
                cells(row, "status").text().unwrap().to_string(),
                cells(row, "attempts").int().unwrap(),
            )
        })
        .collect()
}

/// The firing of the group `route`.
fn firing_of(world: &World, route: &str) -> String {
    let dimensions = format!(r#"{{"http.route":"{route}"}}"#);
    let firing = world
        .firings()
        .into_iter()
        .find(|f| cells(f, "group_dimensions").json().unwrap().to_text() == dimensions)
        .unwrap();
    cells(&firing, "id").text().unwrap().to_string()
}

/// The page of `firing` (every page when none) sent to its one Slack receiver, as the delivery loop
/// records a first attempt: the ledger row, then the row finished.
fn send_page(store: &MemoryStore, firing: Option<&str>) {
    let now = store.db_now().unwrap();
    store.edit(|tables| {
        let mut ledger = Vec::new();
        for row in tables.rows_mut("monitor_delivery") {
            if cells(row, "action").text() != Some("DISPATCH_FIRING")
                || firing.is_some_and(|f| cells(row, "firing_id").text() != Some(f))
            {
                continue;
            }
            set(row, "status", Cell::Text("delivered".into()));
            set(row, "attempts", Cell::Int(1));
            ledger.push(vec![
                (
                    "id".into(),
                    Cell::Text(format!("n-{}", cells(row, "id").text().unwrap())),
                ),
                ("monitor_id".into(), cells(row, "monitor_id").clone()),
                ("firing_id".into(), cells(row, "firing_id").clone()),
                ("receiver_type".into(), Cell::Text("slack".into())),
                ("receiver_key".into(), Cell::Text("slack:C1:firing".into())),
                ("sent_at".into(), Cell::Time(now)),
            ]);
        }
        tables.rows_mut("monitor_notifications").extend(ledger);
    });
}

fn entries(journal: &Journal) -> Vec<String> {
    journal.lock().unwrap().clone()
}

fn count(journal: &[String], entry: &str) -> usize {
    journal.iter().filter(|e| *e == entry).count()
}

fn unsent_lines(world: &World) -> Vec<String> {
    world
        .signals
        .lines_starting("monitor_evaluator.handed_sends_unsent")
}

/// The first page's firing and id.
fn first_page(world: &World) -> (String, String) {
    let page = world.deliveries()[0].clone();
    (
        cells(&page, "firing_id").text().unwrap().to_string(),
        cells(&page, "id").text().unwrap().to_string(),
    )
}

/// `monitor_firings_total{state}` so far.
fn firings_counted(world: &World, state: &str) -> f64 {
    world
        .signals
        .counts
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, labels, _)| {
            name == MONITOR_FIRINGS_TOTAL && labels.iter().any(|(k, v)| k == "state" && v == state)
        })
        .map(|(_, _, value)| value)
        .sum()
}

/// The page is still waiting for a send place when the recovery would close its firing: that try of the
/// write phase is given up before the close (the guard abandoned, the slot ended), the check asks again
/// every 0.25 s holding neither, and once the page's first attempt has ended the next try closes the
/// firing and queues its all-clear.
#[test]
fn a_recovery_waits_holding_nothing_until_its_pages_first_attempt_ends() {
    let (world, journal) = paged(0.0, Some(38.0));
    let store = Interleaved::new(&world.store)
        .with_journal(Arc::clone(&journal))
        .before(
            "abandon_write_guard",
            Box::pin(async { send_page(&world.store, None) }),
        );
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    let all = entries(&journal);
    let first = all.iter().position(|e| e == "page_pending").unwrap();
    // The lifecycle read again (`check_lifecycle`) before the next try.
    assert_eq!(
        all[first..first + 8],
        [
            "page_pending",
            "abandon_write_guard",
            "write_slot ends",
            "sleep 0.25",
            "page_pending",
            "check_lifecycle",
            "write_slot begins",
            "write_guard",
        ]
    );
    assert_eq!(
        count(&all, "page_pending"),
        3,
        "the gate, the wait, the gate again"
    );
    assert_eq!(count(&all, "close_firing_with_monitor_state"), 1);
    assert!(
        all.iter()
            .position(|e| e == "close_firing_with_monitor_state")
            .unwrap()
            > all.iter().rposition(|e| e == "page_pending").unwrap()
    );
    assert_eq!(world.state(), "resolved");
    assert_eq!(
        rows(&world),
        vec![
            ("DISPATCH_FIRING".into(), "delivered".into(), 1),
            ("DISPATCH_RESOLVED".into(), "pending".into(), 0),
        ]
    );
    // The all-clear is handed over once, after the wait.
    let all_clear = cells(&world.deliveries()[1], "id")
        .text()
        .unwrap()
        .to_string();
    assert_eq!(*handed.lock().unwrap(), vec![all_clear]);
    assert!(unsent_lines(&world).is_empty());
}

/// A page whose send is under way (claimed, its lease live) is waited for too, and the line says who
/// sends it. No read starts once the bound has passed: three polls in the second the bound allows, the
/// last sleep ending at the bound, and the next try's gate reads nothing, the page read already. Past
/// the bound the recovery commits with the page still being sent, and says so once.
#[test]
fn past_its_bound_a_recovery_commits_with_its_page_unsent_and_says_so_once() {
    let (world, journal) = paged(0.0, Some(1.0));
    let lease_until = plus(world.store.db_now().unwrap(), 600);
    world.store.edit(|tables| {
        for row in tables.rows_mut("monitor_delivery") {
            set(row, "attempts", Cell::Int(1));
            set(row, "lease_owner", Cell::Text("evaluator-b".into()));
            set(row, "lease_until", Cell::Time(lease_until));
        }
    });
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(*world.host.slept.lock().unwrap(), vec![0.25; 4]);
    assert_eq!(
        count(&entries(&journal), "page_pending"),
        4,
        "the gate and three polls"
    );
    assert_eq!(world.state(), "resolved");
    assert_eq!(
        rows(&world),
        vec![
            ("DISPATCH_FIRING".into(), "pending".into(), 1),
            ("DISPATCH_RESOLVED".into(), "pending".into(), 0),
        ]
    );
    let (firing, page) = first_page(&world);
    assert_eq!(
        unsent_lines(&world),
        vec![unsent_line(&firing, &page, "replica:evaluator-b", "1.0")]
    );
}

/// The bound passed 25 s before the recovery: the check's query ran 63 s of a 38 s bound.
const PASSED: Option<f64> = Some(-25.0);

/// a check whose query outlasted the bound reaches its recovery with the page never read. It
/// reads it once, within 1 s: the page went out long before, so the recovery commits without a line.
#[test]
fn past_its_bound_a_recovery_reads_its_unread_page_once_and_says_nothing_when_it_went_out() {
    let (world, journal) = paged(0.0, PASSED);
    send_page(&world.store, None);
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "page_pending"), 1);
    assert_eq!(
        world.store.page_read_budgets(),
        vec![PAST_BOUND_PAGE_READ_SECONDS]
    );
    assert!(world.host.slept.lock().unwrap().is_empty());
    assert_eq!(world.state(), "resolved");
    assert_eq!(
        rows(&world),
        vec![
            ("DISPATCH_FIRING".into(), "delivered".into(), 1),
            ("DISPATCH_RESOLVED".into(), "pending".into(), 0),
        ]
    );
    assert!(unsent_lines(&world).is_empty());
}

/// the same with the page still waiting for a send place: the one read finds it, and the
/// recovery commits at once and names it, as at the bound.
#[test]
fn past_its_bound_a_recovery_whose_unread_page_is_pending_names_it_and_commits() {
    let (world, journal) = paged(0.0, PASSED);
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "page_pending"), 1);
    assert_eq!(
        world.store.page_read_budgets(),
        vec![PAST_BOUND_PAGE_READ_SECONDS]
    );
    assert!(world.host.slept.lock().unwrap().is_empty());
    assert_eq!(world.state(), "resolved");
    let (firing, page) = first_page(&world);
    assert_eq!(
        unsent_lines(&world),
        vec![unsent_line(&firing, &page, "queued", "0.0")]
    );
}

/// past the bound, a read that fails or runs out of time fails nothing: the recovery commits
/// and the line says the page could not be read, as before.
#[test]
fn past_its_bound_a_page_read_that_fails_or_runs_out_of_time_is_said_and_the_recovery_commits() {
    for fails in [true, false] {
        let (world, journal) = paged(0.0, PASSED);
        if fails {
            world.store.fail_next("page_pending");
        } else {
            world.store.page_reads_out_of_time(1);
        }
        let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
        let handed = Mutex::new(Vec::new());
        assert_eq!(
            next_check(&world, &store, &handed).unwrap().outcome,
            "completed",
            "fails={fails}"
        );
        assert_eq!(
            count(&entries(&journal), "page_pending"),
            1,
            "fails={fails}"
        );
        assert_eq!(world.state(), "resolved", "fails={fails}");
        let (firing, _) = first_page(&world);
        assert_eq!(
            unsent_lines(&world),
            vec![unsent_line(&firing, "unknown", "unread", "0.0")],
            "fails={fails}"
        );
    }
}

/// A monitor grouped by route whose first check paged `/a` and `/b`, its next point recovering both,
/// with the pages of the routes in `sent` gone out; the host bounds a page wait at `bound` seconds
/// from now.
fn two_groups_paged(sent: &[&str], bound: Option<f64>) -> (World, Journal) {
    let spec = MonitorSpec {
        group_by: Some("http.route"),
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        DUE,
        vec![
            Answer::Groups(vec![("/a".into(), Some(25.0)), ("/b".into(), Some(30.0))]),
            Answer::Groups(vec![("/a".into(), Some(0.0)), ("/b".into(), Some(0.0))]),
        ],
    );
    assert_eq!(world.check().outcome, "completed");
    for route in sent {
        send_page(&world.store, Some(&firing_of(&world, route)));
    }
    let journal = journaled(&world, bound);
    (world, journal)
}

/// past the bound, each recovering group reads its own page once: `/a`'s went out and closes
/// without a word, `/b`'s still waits for a send place and is named, once.
#[test]
fn past_its_bound_each_recovering_group_reads_its_own_page_once() {
    let (world, journal) = two_groups_paged(&["/a"], PASSED);
    let b = firing_of(&world, "/b");
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "page_pending"), 2);
    assert!(world
        .firings()
        .iter()
        .all(|f| cells(f, "ended_at").time().is_some()));
    let b_page = world
        .deliveries()
        .iter()
        .find(|row| {
            cells(row, "firing_id").text() == Some(b.as_str())
                && cells(row, "action").text() == Some("DISPATCH_FIRING")
        })
        .map(|row| cells(row, "id").text().unwrap().to_string())
        .unwrap();
    assert_eq!(
        unsent_lines(&world),
        vec![unsent_line(&b, &b_page, "queued", "0.0")]
    );
}

/// past the bound, a grouped check's page reads share one second, so a check spends at most
/// that on them. Both pages went out. When `/a`'s read takes 0.4 s, `/b`'s gets the 0.6 s left and
/// both close without a word; when it takes 1.5 s, `/b`'s page is not read and is said as unread,
/// once. Both groups close either way.
#[test]
fn past_its_bound_a_grouped_checks_page_reads_share_one_second() {
    for first_read in [0.4, 1.5] {
        let (world, journal) = two_groups_paged(&["/a", "/b"], PASSED);
        let host = &world.host;
        let store = Interleaved::new(&world.store)
            .with_journal(Arc::clone(&journal))
            .before(
                "page_pending",
                Box::pin(async move { *host.monotonic.lock().unwrap() += first_read }),
            );
        let handed = Mutex::new(Vec::new());
        assert_eq!(
            next_check(&world, &store, &handed).unwrap().outcome,
            "completed",
            "first_read={first_read}"
        );
        assert!(
            world
                .firings()
                .iter()
                .all(|f| cells(f, "ended_at").time().is_some()),
            "first_read={first_read}"
        );
        let budgets = world.store.page_read_budgets();
        if first_read < PAST_BOUND_PAGE_READ_SECONDS {
            assert_eq!(budgets.len(), 2, "{budgets:?}");
            assert_eq!(budgets[0], PAST_BOUND_PAGE_READ_SECONDS);
            assert!(
                (budgets[1] - (PAST_BOUND_PAGE_READ_SECONDS - first_read)).abs() < 1e-9,
                "{budgets:?}"
            );
            assert!(unsent_lines(&world).is_empty());
        } else {
            assert_eq!(budgets, vec![PAST_BOUND_PAGE_READ_SECONDS]);
            let b = firing_of(&world, "/b");
            assert_eq!(
                unsent_lines(&world),
                vec![unsent_line(&b, "unknown", "unread", "0.0")]
            );
        }
    }
}

/// A gate read that runs out of its budget (a lock, or no connection, until the bound) is the bound,
/// not a failure: the recovery commits, and the line says the page could not be read.
#[test]
fn a_gate_read_out_of_time_commits_the_recovery_and_says_the_page_was_unread() {
    let (world, journal) = paged(0.0, Some(38.0));
    world.store.page_reads_out_of_time(1);
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert!(world.host.slept.lock().unwrap().is_empty());
    assert_eq!(count(&entries(&journal), "page_pending"), 1);
    assert_eq!(world.state(), "resolved");
    let (firing, _) = first_page(&world);
    assert_eq!(
        unsent_lines(&world),
        vec![unsent_line(&firing, "unknown", "unread", "0.0")]
    );
}

/// A poll that runs out of time ends the wait, and the next try's gate decides: before the bound it
/// reads again (and waits again); at the bound it reads nothing and names the page as it was last read.
#[test]
fn a_poll_out_of_time_ends_the_wait_and_past_the_bound_the_gate_names_the_page_last_read() {
    let (world, journal) = paged(0.0, Some(0.5));
    let store = Interleaved::new(&world.store)
        .with_journal(Arc::clone(&journal))
        .before(
            "abandon_write_guard",
            Box::pin(async { world.store.page_reads_out_of_time(1) }),
        );
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    // The gate (queued), the poll (out of time), the gate again (queued); the second wait's sleep
    // reaches the bound, so neither it nor the last gate reads.
    assert_eq!(count(&entries(&journal), "page_pending"), 3);
    assert_eq!(*world.host.slept.lock().unwrap(), vec![0.25, 0.25]);
    let (firing, page) = first_page(&world);
    assert_eq!(
        unsent_lines(&world),
        vec![unsent_line(&firing, &page, "queued", "0.5")]
    );
    assert_eq!(world.state(), "resolved");
}

/// A failed poll ends the wait and the next try's gate reads again: the check completes once that read
/// does. A failed gate read fails the check.
#[test]
fn a_failed_poll_retries_the_gate_and_only_a_failed_gate_read_fails_the_check() {
    let (world, journal) = paged(0.0, Some(38.0));
    let store = Interleaved::new(&world.store)
        .with_journal(Arc::clone(&journal))
        .before(
            "abandon_write_guard",
            Box::pin(async {
                world.store.fail_next("page_pending");
                send_page(&world.store, None);
            }),
        );
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "page_pending"), 3);
    assert_eq!(world.state(), "resolved");

    let (world, journal) = paged(0.0, Some(38.0));
    world.store.fail_next("page_pending");
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert!(matches!(
        next_check(&world, &store, &handed),
        Err(CheckFailure::Store(_))
    ));
    assert_eq!(world.state(), "firing");
    assert_eq!(rows(&world).len(), 1, "no all-clear");
}

/// When the process ends the wait (shutting down, say), the recovery commits at once, without a
/// line.
#[test]
fn a_wait_the_process_cuts_commits_at_once_without_a_line() {
    let (world, journal) = paged(0.0, Some(38.0));
    *world.host.page_wait_cut.lock().unwrap() = true;
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "page_pending"), 1);
    assert!(world.host.slept.lock().unwrap().is_empty());
    assert!(unsent_lines(&world).is_empty());
    assert_eq!(world.state(), "resolved");
}

/// The lifecycle turns paused or unavailable while the check waits: read again once the wait ends, it
/// refuses the rest of the check, whether the page went out or the bound came first. No recovery, no
/// all-clear, and the point isn't completed: it is looked at again in a minute.
#[test]
fn a_lifecycle_paused_or_unavailable_during_the_wait_refuses_the_rest_of_the_check() {
    for (lifecycle, refusal) in [
        (CheckLifecycle::Paused, "lifecycle_paused"),
        (CheckLifecycle::Unavailable, "lifecycle_unavailable"),
    ] {
        for page_sent in [true, false] {
            let (world, journal) = paged(0.0, Some(if page_sent { 38.0 } else { 1.0 }));
            let before = world.monitor().unwrap();
            let store = Interleaved::new(&world.store)
                .with_journal(Arc::clone(&journal))
                .before(
                    "abandon_write_guard",
                    Box::pin(async {
                        world.store.set_lifecycle(lifecycle);
                        if page_sent {
                            send_page(&world.store, None);
                        }
                    }),
                );
            let handed = Mutex::new(Vec::new());
            let clock = plus(due(&world), 150);
            let outcome = next_check(&world, &store, &handed).unwrap();
            let case = format!("{refusal} page_sent={page_sent}");
            assert_eq!(outcome.outcome, "lifecycle_refused", "{case}");
            assert_eq!(outcome.refusal.as_deref(), Some(refusal), "{case}");
            assert_skipped(&world, refusal);
            assert_eq!(world.state(), "firing", "{case}");
            assert!(
                world
                    .firings()
                    .iter()
                    .all(|f| cells(f, "ended_at").time().is_none()),
                "{case}"
            );
            assert!(
                rows(&world)
                    .iter()
                    .all(|(action, _, _)| action == "DISPATCH_FIRING"),
                "no all-clear: {case}"
            );
            let monitor = world.monitor().unwrap();
            assert_eq!(
                cells(&monitor, "last_evaluated_at"),
                cells(&before, "last_evaluated_at"),
                "{case}"
            );
            assert_eq!(
                cells(&monitor, "next_eval_at").time(),
                Some(plus(clock, 60)),
                "looked at again in a minute: {case}"
            );
            assert!(handed.lock().unwrap().is_empty(), "{case}");
            assert!(unsent_lines(&world).is_empty(), "{case}");
        }
    }
}

/// Two groups recover in one check: `/a`'s page has gone out, `/b`'s waits. `/a` closes in the first
/// try, which `/b`'s page then stops; the next try finds `/a` closed. `/a`'s close is carried to the
/// try that completes: each group's resolution is counted once and each gets one all-clear.
#[test]
fn a_grouped_retry_counts_each_resolution_once() {
    let spec = MonitorSpec {
        group_by: Some("http.route"),
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        DUE,
        vec![
            Answer::Groups(vec![("/a".into(), Some(25.0)), ("/b".into(), Some(30.0))]),
            Answer::Groups(vec![("/a".into(), Some(0.0)), ("/b".into(), Some(0.0))]),
        ],
    );
    assert_eq!(world.check().outcome, "completed");
    let (a, b) = (firing_of(&world, "/a"), firing_of(&world, "/b"));
    send_page(&world.store, Some(&a));
    let journal = journaled(&world, Some(38.0));
    let resolved_before = firings_counted(&world, "resolved");
    let store = Interleaved::new(&world.store)
        .with_journal(Arc::clone(&journal))
        .before(
            "abandon_write_guard",
            Box::pin(async { send_page(&world.store, Some(&b)) }),
        );
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "abandon_write_guard"), 1);
    assert_eq!(firings_counted(&world, "resolved") - resolved_before, 2.0);
    for firing in [&a, &b] {
        let all_clears = world
            .deliveries()
            .iter()
            .filter(|row| {
                cells(row, "firing_id").text() == Some(firing.as_str())
                    && cells(row, "action").text() == Some("DISPATCH_RESOLVED")
            })
            .count();
        assert_eq!(all_clears, 1, "{firing}");
    }
}

/// A send whose lease ran out with no answer recorded (`attempts` 1: its replica stopped mid-send) no
/// longer holds the page, so the check doesn't wait for it: the recovery commits at once. (The row is a
/// proxy: the dispatcher may or may not have read the firing before that replica stopped.)
#[test]
fn a_page_whose_send_lease_ran_out_is_not_waited_for() {
    let (world, journal) = paged(0.0, Some(38.0));
    let lease_until = plus(world.store.db_now().unwrap(), -1);
    world.store.edit(|tables| {
        for row in tables.rows_mut("monitor_delivery") {
            set(row, "attempts", Cell::Int(1));
            set(row, "lease_owner", Cell::Text("evaluator-b".into()));
            set(row, "lease_until", Cell::Time(lease_until));
        }
    });
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "page_pending"), 1);
    assert!(world.host.slept.lock().unwrap().is_empty());
    assert_eq!(world.state(), "resolved");
    assert!(unsent_lines(&world).is_empty());
}

/// Without a wait bound, the recovery commits at once and nothing more is read.
#[test]
fn without_a_bound_a_recovery_commits_at_once_and_reads_nothing_more() {
    let (world, journal) = paged(0.0, None);
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "page_pending"), 0);
    assert!(world.host.slept.lock().unwrap().is_empty());
    assert_eq!(world.state(), "resolved");
}

/// A check whose point doesn't close the firing (still breaching) reads nothing more either.
#[test]
fn a_check_that_closes_nothing_reads_no_page() {
    let (world, journal) = paged(25.0, Some(38.0));
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    assert_eq!(count(&entries(&journal), "page_pending"), 0);
    assert_eq!(world.state(), "firing");
}

/// A grouped check commits each group's transition in its own transaction, so a group that opened
/// before another's recovery gave up the try stays opened: the next try finds it firing and writes it
/// nothing more, and its page, committed in the first try, is handed over once with the all-clear.
#[test]
fn a_grouped_recovery_waits_and_the_group_opened_before_it_stays_opened_once() {
    let spec = MonitorSpec {
        group_by: Some("http.route"),
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        DUE,
        vec![
            Answer::Groups(vec![("/a".into(), Some(25.0))]),
            Answer::Groups(vec![("/b".into(), Some(30.0)), ("/a".into(), Some(0.0))]),
        ],
    );
    assert_eq!(world.check().outcome, "completed");
    let journal = journaled(&world, Some(38.0));
    let a = firing_of(&world, "/a");
    let store = Interleaved::new(&world.store)
        .with_journal(Arc::clone(&journal))
        .before(
            "abandon_write_guard",
            Box::pin(async { send_page(&world.store, Some(&a)) }),
        );
    let handed = Mutex::new(Vec::new());
    assert_eq!(
        next_check(&world, &store, &handed).unwrap().outcome,
        "completed"
    );
    let all = entries(&journal);
    assert_eq!(count(&all, "abandon_write_guard"), 1);
    assert_eq!(
        count(&all, "create_firing_only"),
        1,
        "/b opened in the first try only"
    );
    let b = firing_of(&world, "/b");
    let of = |firing: &str, action: &str| -> Vec<String> {
        world
            .deliveries()
            .iter()
            .filter(|row| {
                cells(row, "firing_id").text() == Some(firing)
                    && cells(row, "action").text() == Some(action)
            })
            .map(|row| cells(row, "id").text().unwrap().to_string())
            .collect()
    };
    let b_page = of(&b, "DISPATCH_FIRING");
    let a_all_clear = of(&a, "DISPATCH_RESOLVED");
    assert_eq!(b_page.len(), 1);
    assert_eq!(a_all_clear.len(), 1);
    assert!(
        of(&b, "DISPATCH_REPEAT").is_empty(),
        "no repeat while /b's page is queued"
    );
    let mut handed = handed.lock().unwrap().clone();
    handed.sort();
    let mut expected = vec![b_page[0].clone(), a_all_clear[0].clone()];
    expected.sort();
    assert_eq!(handed, expected);
    assert_eq!(world.state(), "firing");
}

/// A lease lost while the check waits ends the wait at once, and the check writes nothing: the next
/// try's writes are refused by the fence, so the firing stays open with no all-clear queued.
#[test]
fn a_check_whose_lease_is_lost_during_the_wait_writes_nothing() {
    let (world, journal) = paged(0.0, Some(38.0));
    let alive = AtomicBool::new(true);
    let store = Interleaved::new(&world.store)
        .with_journal(Arc::clone(&journal))
        .before(
            "abandon_write_guard",
            Box::pin(async {
                // Another replica claimed the monitor: this check's lease is gone.
                alive.store(false, Ordering::SeqCst);
                world.store.edit(|tables| {
                    for row in tables.rows_mut("monitors") {
                        set(
                            row,
                            "lease_token",
                            Cell::Uuid("bbbbbbbb-0000-4000-8000-000000000002".into()),
                        );
                    }
                });
            }),
        );
    let clock = plus(due(&world), 150);
    world.store.set_db_now(clock);
    world.host.set(clock);
    let claimed = world.claim();
    let bound = world.bound();
    let runner = CheckRunner {
        store: &store,
        reader: &world.reader,
        host: &bound,
        signals: &world.signals,
        parser: Arc::new(trees()),
        caches: &world.caches,
        config: CheckConfig::default(),
    };
    let lease_alive = || alive.load(Ordering::SeqCst);
    let hand_over = |_: &str, _: &[String]| panic!("nothing to hand over");
    let outcome = block_on(runner.run(
        INSTALLATION,
        &claimed,
        &lease_alive,
        Some(150.0),
        None,
        &hand_over,
    ))
    .unwrap();
    assert_eq!(outcome.outcome, "refused");
    let all = entries(&journal);
    assert_eq!(count(&all, "page_pending"), 1, "the gate only: no poll");
    assert!(world.host.slept.lock().unwrap().is_empty());
    assert_eq!(world.state(), "firing");
    assert_eq!(
        rows(&world),
        vec![("DISPATCH_FIRING".into(), "pending".into(), 0)]
    );
    assert!(world
        .firings()
        .iter()
        .all(|f| cells(f, "ended_at").time().is_none()));
    assert!(unsent_lines(&world).is_empty());
}
