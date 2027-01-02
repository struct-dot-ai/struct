//! Exercise threshold checks against one installation's in-memory store, from the runner through
//! state transitions, health updates and final write-back.

mod support;

use struct_monitors::check_runner::{gap_marker, CheckOutcome};
use struct_monitors::model::{Monitor, RowOwner};
use struct_monitors::monitor_health::unhealthy_episode;
use struct_monitors::reader::ReadErrorClass;
use struct_monitors::signals::Level;
use struct_monitors::store::CheckLifecycle;
use struct_monitors_test_store::{firing_from_row, firing_to_row, set, Cell};
use support::interleave::Interleaved;
use support::*;

/// Log line and counter for a missing delivery row.
const OWED_MISSING: &str = "monitor_evaluator.delivery_owed_missing";
const OWED_MISSING_TOTAL: &str = "monitor_evaluator_delivery_owed_missing_total";

/// The tripwire's lines, with their levels.
fn owed_missing_lines(world: &World) -> Vec<(Level, String)> {
    world
        .signals
        .lines
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, line)| line.starts_with(OWED_MISSING))
        .cloned()
        .collect()
}

/// A queued delivery row of `firing_id` written by another writer, which the unique index then holds.
fn seed_delivery(world: &World, firing_id: &str, action: &str) {
    world.store.edit(|tables| {
        tables.rows_mut("monitor_delivery").push(vec![
            ("id".into(), Cell::Text(format!("another-{action}"))),
            ("monitor_id".into(), Cell::Text("m1".into())),
            ("firing_id".into(), Cell::Text(firing_id.into())),
            ("action".into(), Cell::Text(action.into())),
            ("status".into(), Cell::Text("pending".into())),
        ]);
    });
}

fn firing_states(world: &World) -> Vec<(String, bool)> {
    world
        .firings()
        .iter()
        .map(|f| {
            (
                cells(f, "state").text().unwrap().to_string(),
                cells(f, "ended_at").is_null(),
            )
        })
        .collect()
}

fn actions(world: &World) -> Vec<String> {
    world
        .deliveries()
        .iter()
        .map(|d| cells(d, "action").text().unwrap().to_string())
        .collect()
}

#[test]
fn no_breach_writes_the_state_the_outcome_and_the_next_point() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(3.0))],
    );
    let outcome = world.check();
    assert_eq!(outcome.outcome, "completed");
    assert!(outcome.as_of);
    let monitor = world.monitor().unwrap();
    assert_eq!(cells(&monitor, "current_state").text(), Some("inactive"));
    assert_eq!(
        cells(&monitor, "next_eval_at").time(),
        Some(t("2026-10-02T12:05:00Z"))
    );
    assert_eq!(
        cells(&monitor, "last_evaluated_at").time(),
        Some(t("2026-10-02T12:02:30Z"))
    );
    assert_eq!(cells(&monitor, "lease_token"), &Cell::Null);
    assert_eq!(cells(&monitor, "attempts").int(), Some(0));
    // claimed_at survives the write-back.
    assert_eq!(
        cells(&monitor, "claimed_at").time(),
        Some(t("2026-10-02T12:02:30Z"))
    );
    assert!(world.firings().is_empty());
    let outcomes = world
        .store
        .dump()
        .rows("monitor_evaluation_outcomes")
        .to_vec();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(cells(&outcomes[0], "status").text(), Some("evaluated"));
    assert_eq!(
        cells(&outcomes[0], "groups").json().unwrap().to_text(),
        r#"[{"key":"{}","outcome":"clear","evaluated_at":"2026-10-02T12:00:00+00:00","limitations":[]}]"#
    );
    assert!(world
        .lines("monitor_evaluator.transition_committed")
        .is_empty());
}

/// Every read a check sent: its SQL, and whether it carried any setting beyond the query limits.
fn reads(world: &World) -> Vec<(String, bool)> {
    world
        .reader
        .reads
        .lock()
        .unwrap()
        .iter()
        .map(|read| {
            let extra = read.settings.iter().any(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "max_execution_time"
                        | "max_result_rows"
                        | "result_overflow_mode"
                        | "max_memory_usage"
                        | "max_bytes_to_read"
                        | "readonly"
                )
            });
            (read.sql.clone(), extra)
        })
        .collect()
}

#[test]
fn a_check_reads_in_the_scope_its_host_is_bound_to() {
    let bound_to = |database: &str| {
        let world = World::new(
            MonitorSpec::default(),
            "2026-10-02T12:00:00Z",
            vec![Answer::Value(Some(3.0))],
        );
        *world.host.read_scope.lock().unwrap() =
            Some(struct_ql::scope::ReadScope::single(database));
        assert_eq!(world.check().outcome, "completed");
        reads(&world)
    };
    // Each installation's scope: its database and only query limits.
    let metrics = bound_to("metrics");
    let other = bound_to("struct");
    for (sent, database) in [(&metrics, "metrics"), (&other, "struct")] {
        assert_eq!(sent.iter().filter(|(sql, _)| catalog_read(sql)).count(), 4);
        for (sql, carried) in sent {
            assert!(!carried, "{sql}");
            if catalog_read(sql) {
                assert!(
                    sql.contains(&format!(" FROM {database}.rollup_"))
                        || sql.contains(&format!(" FROM {database}.ingested_at_cutovers")),
                    "{sql}"
                );
            }
        }
    }
    // The condition itself reads the same either way.
    let conditions = |sent: &[(String, bool)]| -> Vec<String> {
        sent.iter()
            .filter(|(sql, _)| !catalog_read(sql))
            .map(|(sql, _)| sql.clone())
            .collect()
    };
    assert_eq!(conditions(&metrics).len(), 1);
    assert_eq!(conditions(&metrics), conditions(&other));
}

#[test]
fn the_readiness_read_names_the_scopes_database() {
    let world = each_new_row_world(struct_ql::value::RowValue::Map(Vec::new()));
    *world.host.read_scope.lock().unwrap() = Some(struct_ql::scope::ReadScope::single("metrics"));
    answer_next_reads(&world, Answer::Rows(Vec::new()));
    world.check();
    let table = "metrics.logs_ingested_at_status";
    let reads = world.reader.reads.lock().unwrap().clone();
    assert_eq!(reads.len(), 1);
    assert_eq!(
        reads[0].sql,
        format!("SELECT ready, parts_without_column, parts_visible FROM {table}")
    );
    assert!(reads[0].settings.is_empty());
    // An empty answer holds the check with a text that names the view it read, and is kept.
    let text = world.caches.ingested_at.lock().unwrap().why.clone();
    assert!(
        text.contains(&format!("its status view, {table}, can't be read")),
        "{text}"
    );
    let firings = world.firings();
    assert_eq!(firings.len(), 1);
    assert_eq!(cells(&firings[0], "state").text(), Some("evaluation_error"));
    let details = cells(&firings[0], "evaluation_details").json().unwrap();
    assert_eq!(
        details.get("evaluation_error").and_then(|v| v.as_str()),
        Some(text.as_str())
    );
}

#[test]
fn gaps_and_episodes_keep_the_monitors_owner_even_when_only_the_installation_is_known() {
    let now = t("2026-10-02T12:00:00Z");
    let mut monitor = Monitor::unsaved(now);
    assert_eq!(monitor.owner, RowOwner::Supplied(String::new()));
    assert_eq!(monitor.owner.effective(), "");

    let installed = RowOwner::NotStored {
        installation: "B/raw".into(),
    };
    let supplied = RowOwner::Supplied("B/raw".into());
    assert_ne!(installed, supplied);
    assert_eq!(installed.effective(), supplied.effective());
    assert_eq!(installed.effective(), "B/raw");
    let absent = RowOwner::NotStored {
        installation: String::new(),
    };
    assert_ne!(monitor.owner, absent);

    for (owner, effective) in [
        (monitor.owner.clone(), ""),
        (RowOwner::Supplied("X".into()), "X"),
        (installed, "B/raw"),
    ] {
        monitor.owner = owner.clone();
        let gap = gap_marker(&monitor, now, 1, "gap".into(), now);
        let episode = unhealthy_episode(&monitor, "failure", now, "episode".into(), now);
        assert_eq!(gap.owner, owner);
        assert_eq!(episode.owner, owner);
        assert_eq!(owner.effective(), effective);
        // One installation's row stores no owner: whatever the gap's, it reads back as the
        // installation's.
        let row = firing_to_row(&gap);
        let mut different = gap.clone();
        different.owner = RowOwner::Supplied("another".into());
        assert_eq!(row, firing_to_row(&different));
        assert_eq!(
            firing_from_row(&row, INSTALLATION).map(|f| f.owner),
            Some(RowOwner::NotStored {
                installation: INSTALLATION.into()
            })
        );
    }
}

#[test]
fn a_failed_retrys_metrics_name_the_installation_as_their_context() {
    let due = "2026-10-02T12:00:00Z";
    let world = World::new(
        MonitorSpec::default(),
        due,
        vec![Answer::Fail("read failed".into(), ReadErrorClass::Network)],
    );
    world.store.edit(|tables| {
        let row = &mut tables.rows_mut("monitors")[0];
        set(row, "retry_eval_at", Cell::Time(t(due)));
        set(row, "failed_checks_in_a_row", Cell::Int(2));
    });
    let outcome = world.check_at(plus(t(due), 150)).unwrap();
    assert_eq!(outcome.outcome, "completed");
    let states: Vec<String> = world
        .firings()
        .iter()
        .map(|f| cells(f, "state").text().unwrap().to_string())
        .collect();
    assert_eq!(states, vec!["evaluation_error", "unhealthy"]);

    let counts = world.signals.counts.lock().unwrap();
    for (metric, n) in [
        ("monitor_evaluations_total", 1),
        ("monitor_evaluation_duration_ms", 1),
        ("monitor_evaluation_retries_total", 1),
        ("monitor_firings_total", 2),
    ] {
        let labels: Vec<_> = counts
            .iter()
            .filter(|(name, _, _)| name == metric)
            .flat_map(|(_, attrs, _)| attrs)
            .filter(|(key, _)| key == "evaluation_context")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(labels, vec![INSTALLATION; n], "{metric}");
    }
}

#[test]
fn a_breach_pages_with_its_row_its_facts_and_its_commit_line() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    let outcome = world.check();
    assert_eq!(outcome.outcome, "completed");
    let firings = world.firings();
    assert_eq!(firing_states(&world), vec![("firing".to_string(), true)]);
    let firing = &firings[0];
    assert_eq!(cells(firing, "query_value"), &Cell::Float(25.0));
    assert_eq!(
        cells(firing, "started_at").time(),
        Some(t("2026-10-02T12:00:00Z"))
    );
    let facts = cells(firing, "evaluation_details")
        .json()
        .unwrap()
        .get("facts")
        .unwrap()
        .clone();
    assert_eq!(facts.get("as_of"), Some(&json(r#""2026-10-02T12:00:00Z""#)));
    assert_eq!(facts.get("current"), Some(&json("25.0")));
    assert_eq!(actions(&world), vec!["DISPATCH_FIRING"]);
    assert_eq!(world.state(), "firing");
    // The re-offer in the write-back is refused by the unique row: one row, one hand-over.
    assert_eq!(outcome.delivery_ids.len(), 1);
    assert_eq!(world.handed.lock().unwrap().len(), 1);
    let lines = world.lines("monitor_evaluator.transition_committed");
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("action=DISPATCH_FIRING"));
    assert!(lines[0].ends_with(
        "point=2026-10-02T12:00:00+00:00 claimed_at=2026-10-02T12:02:30+00:00 hold_seconds=150"
    ));
}

#[test]
fn for_seconds_holds_a_breach_pending_then_pages_once() {
    let spec = MonitorSpec {
        for_seconds: 600,
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.check();
    assert_eq!(firing_states(&world), vec![("pending".to_string(), true)]);
    assert_eq!(world.state(), "pending");
    assert!(world.deliveries().is_empty());
    assert!(world
        .lines("monitor_evaluator.transition_committed")
        .is_empty());
    world.check(); // 12:05, 300 s pending
    assert_eq!(world.state(), "pending");
    world.check(); // 12:10, 600 s: firing
    assert_eq!(firing_states(&world), vec![("firing".to_string(), true)]);
    assert_eq!(actions(&world), vec!["DISPATCH_FIRING"]);
    assert_eq!(
        world.lines("monitor_evaluator.transition_committed").len(),
        1
    );
}

#[test]
fn a_firing_monitor_repeats_only_when_its_interval_has_passed() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.check();
    world.deliver_all(); // the page went out at 12:02:30
    world.check(); // 12:05: 300 s since the send, interval 600 s: no repeat row
    assert_eq!(actions(&world), vec!["DISPATCH_FIRING"]);
    world.check(); // 12:10: 600 s since the send, the repeat is due
    assert_eq!(actions(&world), vec!["DISPATCH_FIRING", "DISPATCH_REPEAT"]);
    world.check(); // a repeat is pending: no second one
    assert_eq!(actions(&world), vec!["DISPATCH_FIRING", "DISPATCH_REPEAT"]);
    // Repeats are offered, never committed lines.
    assert_eq!(
        world.lines("monitor_evaluator.transition_committed").len(),
        1
    );
}

#[test]
fn a_recovery_hold_reads_recovering_then_resolves_with_its_all_clear() {
    let spec = MonitorSpec {
        recovery_for_seconds: 600,
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.check();
    world.deliver_all();
    world.reader.push(Answer::Value(Some(1.0)));
    world.reader.answers.lock().unwrap().remove(0);
    world.check(); // 12:05 clear: the hold starts at 0
    assert_eq!(world.state(), "recovering");
    let details = cells(&world.firings()[0], "evaluation_details")
        .json()
        .unwrap()
        .clone();
    assert_eq!(
        details.get("recovery").unwrap().to_text(),
        r#"{"since":"2026-10-02T12:05:00+00:00","clear_seconds":0.0,"last_clear_at":"2026-10-02T12:05:00+00:00"}"#
    );
    world.check(); // 12:10: 300 s
    assert_eq!(world.state(), "recovering");
    world.check(); // 12:15: 600 s, resolved
    assert_eq!(firing_states(&world), vec![("resolved".to_string(), false)]);
    assert_eq!(world.state(), "resolved");
    assert_eq!(
        actions(&world),
        vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]
    );
    let lines = world.lines("monitor_evaluator.transition_committed");
    assert_eq!(lines.len(), 2);
    assert!(lines[1].contains("action=DISPATCH_RESOLVED"));
}

#[test]
fn a_breach_during_the_hold_resets_it() {
    let spec = MonitorSpec {
        recovery_for_seconds: 600,
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        "2026-10-02T12:00:00Z",
        vec![
            Answer::Value(Some(25.0)),
            Answer::Value(Some(1.0)),
            Answer::Value(Some(30.0)),
        ],
    );
    world.check();
    world.check();
    assert_eq!(world.state(), "recovering");
    world.check();
    assert_eq!(world.state(), "firing");
    let details = cells(&world.firings()[0], "evaluation_details")
        .json()
        .unwrap()
        .clone();
    assert_eq!(details.get("recovery"), Some(&json("null")));
}

#[test]
fn an_all_clear_nobody_was_paged_for_owes_no_row_but_logs_its_line() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0)), Answer::Value(Some(1.0))],
    );
    world.check();
    // The page was never delivered and is no longer pending (an mcp_only receiver, say).
    world.store.edit(|tables| {
        for row in tables.rows_mut("monitor_delivery").iter_mut() {
            struct_monitors_test_store::set(row, "status", Cell::Text("delivered".into()));
        }
    });
    world.check();
    assert_eq!(firing_states(&world), vec![("resolved".to_string(), false)]);
    assert_eq!(actions(&world), vec!["DISPATCH_FIRING"]);
    let lines = world.lines("monitor_evaluator.transition_committed");
    assert_eq!(lines.len(), 2);
    assert!(lines[1].contains("action=DISPATCH_RESOLVED delivery=none"));
    // No row on purpose: not the tripwire's.
    assert!(owed_missing_lines(&world).is_empty());
}

#[test]
fn grouped_groups_open_on_their_own_and_a_silent_one_expires_with_its_all_clear() {
    let spec = MonitorSpec {
        group_by: Some("http.route"),
        group_expiry_seconds: 600,
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        "2026-10-02T12:00:00Z",
        vec![
            Answer::Groups(vec![("/a".into(), Some(25.0))]),
            Answer::Groups(vec![("/a".into(), Some(25.0)), ("/b".into(), Some(30.0))]),
            Answer::Groups(vec![("/b".into(), Some(30.0))]),
        ],
    );
    world.check();
    assert_eq!(world.state(), "firing");
    world.deliver_all();
    world.check(); // /b appears
    assert_eq!(world.firings().len(), 2);
    let b = world
        .firings()
        .into_iter()
        .find(|f| {
            cells(f, "group_dimensions").json().unwrap().to_text() == r#"{"http.route":"/b"}"#
        })
        .unwrap();
    let details = cells(&b, "evaluation_details").json().unwrap().clone();
    assert_eq!(
        details.get("managed_group_identity_version"),
        Some(&json("1"))
    );
    world.deliver_all();
    world.check(); // 12:10: /a missing, stamped
    let a = world
        .firings()
        .into_iter()
        .find(|f| {
            cells(f, "group_dimensions").json().unwrap().to_text() == r#"{"http.route":"/a"}"#
        })
        .unwrap();
    assert_eq!(
        cells(&a, "evaluation_details")
            .json()
            .unwrap()
            .get("missing_since"),
        Some(&json(r#""2026-10-02T12:10:00+00:00""#))
    );
    world.check(); // 12:15: 300 s missing
    world.check(); // 12:20: 600 s: expired
    let a = world
        .firings()
        .into_iter()
        .find(|f| {
            cells(f, "group_dimensions").json().unwrap().to_text() == r#"{"http.route":"/a"}"#
        })
        .unwrap();
    assert_eq!(cells(&a, "state").text(), Some("expired"));
    let details = cells(&a, "evaluation_details").json().unwrap().clone();
    assert_eq!(
        details.get("expired_reason"),
        Some(&json(r#""stopped_reporting""#))
    );
    assert_eq!(details.get("expired_after_seconds"), Some(&json("600")));
    assert_eq!(world.state(), "firing");
    assert!(actions(&world).contains(&"DISPATCH_RESOLVED".to_string()));
}

#[test]
fn a_silenced_breach_opens_its_firing_with_no_row_and_logs_the_page() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.store.edit(|tables| {
        tables.rows_mut("monitor_silences").push(vec![
            ("id".into(), Cell::Text("s1".into())),
            ("monitor_id".into(), Cell::Text("m1".into())),
            (
                "silenced_until".into(),
                Cell::Time(t("2026-10-02T13:00:00Z")),
            ),
        ]);
    });
    world.check();
    assert_eq!(firing_states(&world), vec![("firing".to_string(), true)]);
    assert!(world.deliveries().is_empty());
    let lines = world.lines("monitor_evaluator.transition_committed");
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("action=DISPATCH_FIRING delivery=none"));
    // A silenced page owes no row: not the tripwire's.
    assert!(owed_missing_lines(&world).is_empty());
}

/// The delivery tripwire: a page whose transaction committed owing its delivery row but
/// got no id back logs `monitor_evaluator.delivery_owed_missing` at ERROR and is counted. A store
/// keeps the row with its transition, so it returns none only when the unique index already holds
/// the firing's page row, which nothing writes before the page commits: another writer's row is
/// seeded here to make the store commit the flip and return no delivery id.
#[test]
fn a_page_committed_without_its_delivery_row_trips_delivery_owed_missing() {
    let spec = MonitorSpec {
        for_seconds: 300,
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.check(); // 12:00: pending, which owes no row
    let firing_id = cells(&world.firings()[0], "id").text().unwrap().to_string();
    seed_delivery(&world, &firing_id, "DISPATCH_FIRING");
    let outcome = world.check(); // 12:05: 300 s pending, the flip pages
    assert_eq!(firing_states(&world), vec![("firing".to_string(), true)]);
    // The flip committed and its store returned no id; the write-back's re-offer wrote none either.
    assert!(outcome.delivery_ids.is_empty());
    let lines = world.lines("monitor_evaluator.transition_committed");
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains(&format!(
        "firing={firing_id} action=DISPATCH_FIRING delivery=none"
    )));
    assert_eq!(
        owed_missing_lines(&world),
        vec![(
            Level::Error,
            texts::owed_missing(&firing_id, "DISPATCH_FIRING")
        )]
    );
    assert_eq!(
        world.signals.counted(
            OWED_MISSING_TOTAL,
            &[
                ("evaluation_context", INSTALLATION),
                ("action", "DISPATCH_FIRING")
            ]
        ),
        1.0
    );
    assert_eq!(world.signals.counted(OWED_MISSING_TOTAL, &[]), 1.0);
}

/// The same for an all-clear, whose row only the store knows is owed: the close's own query found it
/// owed (the page was delivered) and its insert came back empty.
#[test]
fn an_all_clear_committed_without_its_delivery_row_trips_delivery_owed_missing() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0)), Answer::Value(Some(1.0))],
    );
    world.check(); // 12:00: the page and its row
    world.deliver_all();
    let firing_id = cells(&world.firings()[0], "id").text().unwrap().to_string();
    seed_delivery(&world, &firing_id, "DISPATCH_RESOLVED");
    let outcome = world.check(); // 12:05: clear, the close owes its all-clear
    assert_eq!(firing_states(&world), vec![("resolved".to_string(), false)]);
    assert!(outcome.delivery_ids.is_empty());
    assert_eq!(
        owed_missing_lines(&world),
        vec![(
            Level::Error,
            texts::owed_missing(&firing_id, "DISPATCH_RESOLVED")
        )]
    );
    assert_eq!(
        world.signals.counted(
            OWED_MISSING_TOTAL,
            &[
                ("evaluation_context", INSTALLATION),
                ("action", "DISPATCH_RESOLVED")
            ]
        ),
        1.0
    );
    assert_eq!(world.signals.counted(OWED_MISSING_TOTAL, &[]), 1.0);
}

/// Known no-op re-offers trip nothing: the last write-back offers every page and all-clear again,
/// which the unique index turns into nothing once its transition wrote the row, and the
/// reconciler re-drives an all-clear whose row is still queued. Each comes back with no id.
#[test]
fn re_offers_the_unique_index_turns_into_nothing_trip_nothing() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0)), Answer::Value(Some(1.0))],
    );
    let paged = world.check(); // 12:00: the page's row, then its re-offer
    world.deliver_all();
    let closed = world.check(); // 12:05: the all-clear's row, then its re-offer
    let redriven = world.check(); // 12:10: the all-clear, still queued, re-driven
    assert_eq!(
        world
            .lines("reconcile: re-driving 1 lost all-clear(s) for monitor=m1")
            .len(),
        1
    );
    for outcome in [&paged, &closed, &redriven] {
        assert!(outcome.write_back.as_ref().unwrap().delivery_ids.is_empty());
    }
    assert_eq!(paged.delivery_ids.len(), 1);
    assert_eq!(closed.delivery_ids.len(), 1);
    assert!(redriven.delivery_ids.is_empty());
    assert_eq!(
        actions(&world),
        vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]
    );
    assert!(owed_missing_lines(&world).is_empty());
    assert_eq!(world.signals.counted(OWED_MISSING_TOTAL, &[]), 0.0);
}

fn no_data_world(behavior: &'static str) -> World {
    let spec = MonitorSpec {
        aggregation: "avg(duration)",
        op: ">",
        value: 500.0,
        no_data_behavior: behavior,
        ..MonitorSpec::default()
    };
    World::new(
        spec,
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(900.0)), Answer::Value(None)],
    )
}

#[test]
fn ignore_keeps_the_firing_open_through_a_gap_with_one_range_row() {
    let world = no_data_world("ignore");
    world.check();
    for _ in 0..4 {
        world.check();
    }
    let states = firing_states(&world);
    assert!(states.contains(&("firing".to_string(), true)));
    assert_eq!(
        states
            .iter()
            .filter(|(s, open)| s == "no_data" && *open)
            .count(),
        1
    );
    assert_eq!(world.state(), "firing");
}

#[test]
fn resolve_closes_the_firing_as_no_data_timeout_once_with_its_all_clear() {
    let world = no_data_world("resolve");
    world.check();
    world.deliver_all();
    for _ in 0..4 {
        world.check();
    }
    let firing = world
        .firings()
        .into_iter()
        .find(|f| cells(f, "state").text() == Some("resolved"))
        .unwrap();
    assert_eq!(
        cells(&firing, "evaluation_details")
            .json()
            .unwrap()
            .get("resolved_reason"),
        Some(&json(r#""no_data_timeout""#))
    );
    assert_eq!(world.state(), "inactive");
    assert_eq!(
        actions(&world),
        vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]
    );
    let range = world
        .firings()
        .into_iter()
        .find(|f| cells(f, "state").text() == Some("no_data"))
        .unwrap();
    let details = cells(&range, "evaluation_details").json().unwrap().clone();
    assert_eq!(details.get("triggered_resolution"), Some(&json("true")));
}

#[test]
fn alert_opens_one_synthetic_firing_that_closes_when_data_resumes() {
    let spec = MonitorSpec {
        aggregation: "avg(duration)",
        value: 500.0,
        no_data_behavior: "alert",
        ..MonitorSpec::default()
    };
    let world = World::new(
        spec,
        "2026-10-02T12:00:00Z",
        vec![
            Answer::Value(None),
            Answer::Value(None),
            Answer::Value(None),
            Answer::Value(None),
            Answer::Value(Some(10.0)),
        ],
    );
    world.check(); // the range opens
    world.check(); // 300 s
    world.check(); // 600 s: the synthetic alert
    let synthetic = world
        .firings()
        .into_iter()
        .find(|f| {
            cells(f, "evaluation_details")
                .json()
                .unwrap()
                .get("no_data_alert")
                .is_some()
        })
        .unwrap();
    assert_eq!(cells(&synthetic, "state").text(), Some("firing"));
    assert_eq!(world.state(), "firing");
    world.deliver_all();
    world.check(); // the gap goes on: a repeat, not due
    world.check(); // data resumes, below the threshold
    let synthetic = world
        .firings()
        .into_iter()
        .find(|f| {
            cells(f, "evaluation_details")
                .json()
                .unwrap()
                .get("no_data_alert")
                .is_some()
        })
        .unwrap();
    assert_eq!(cells(&synthetic, "state").text(), Some("resolved"));
    assert_eq!(
        cells(&synthetic, "evaluation_details")
            .json()
            .unwrap()
            .get("resolved_reason"),
        Some(&json(r#""data_resumed""#))
    );
    assert!(actions(&world).contains(&"DISPATCH_RESOLVED".to_string()));
}

#[test]
fn a_transient_failure_retries_once_then_counts_and_the_third_opens_the_episode() {
    let network = || {
        Answer::Fail(
            "Network Error: [Errno 104] Connection reset by peer".into(),
            ReadErrorClass::Network,
        )
    };
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![network()],
    );
    let first = world.check();
    assert_eq!(first.outcome, "retry_scheduled");
    let monitor = world.monitor().unwrap();
    assert_eq!(
        cells(&monitor, "retry_eval_at").time(),
        Some(t("2026-10-02T12:00:00Z"))
    );
    assert_eq!(
        cells(&monitor, "next_eval_at").time(),
        Some(t("2026-10-02T12:03:30Z"))
    );
    assert!(world.firings().is_empty());
    for round in 1..=3 {
        // The retry, as of the failed point.
        let retry = world.check_at(t("2026-10-02T12:03:30Z")).unwrap();
        assert_eq!(retry.outcome, "completed", "round {round}");
        let monitor = world.monitor().unwrap();
        assert_eq!(cells(&monitor, "failed_checks_in_a_row").int(), Some(round));
        assert!(cells(&monitor, "last_check_error")
            .text()
            .unwrap()
            .starts_with("a query failed: Network Error"));
        if round < 3 {
            // The next point's first attempt fails and schedules its retry.
            world.store.edit(|tables| {
                let row = &mut tables.rows_mut("monitors")[0];
                struct_monitors_test_store::set(
                    row,
                    "next_eval_at",
                    Cell::Time(t("2026-10-02T12:00:00Z")),
                );
                struct_monitors_test_store::set(
                    row,
                    "retry_eval_at",
                    Cell::Time(t("2026-10-02T12:00:00Z")),
                );
                struct_monitors_test_store::set(
                    row,
                    "last_evaluated_at",
                    Cell::Time(t("2026-10-02T11:00:00Z")),
                );
            });
        }
    }
    let episode = world
        .firings()
        .into_iter()
        .find(|f| cells(f, "state").text() == Some("unhealthy"))
        .unwrap();
    assert!(cells(&episode, "ended_at").is_null());
    let monitor = world.monitor().unwrap();
    assert_eq!(
        cells(&monitor, "unhealthy_since").time(),
        cells(&episode, "started_at").time()
    );
    assert_eq!(world.lines("monitor.cant_check ").len(), 1);
    assert!(actions(&world).contains(&"DISPATCH_FIRING".to_string()));
    // A good check heals it: the episode closes and the count resets.
    world.reader.push(Answer::Value(Some(1.0)));
    world.reader.answers.lock().unwrap().remove(0);
    let ok = world.check_at(t("2026-10-02T12:10:00Z")).unwrap();
    assert_eq!(ok.outcome, "completed");
    let episode = world
        .firings()
        .into_iter()
        .find(|f| cells(f, "state").text() == Some("resolved"))
        .unwrap();
    assert_eq!(
        cells(&episode, "evaluation_details")
            .json()
            .unwrap()
            .get("resolved_reason"),
        Some(&json(r#""checks_succeeded""#))
    );
    let monitor = world.monitor().unwrap();
    assert_eq!(cells(&monitor, "failed_checks_in_a_row").int(), Some(0));
    assert_eq!(cells(&monitor, "unhealthy_since"), &Cell::Null);
}

#[test]
fn a_capacity_refusal_is_held_then_released_with_the_due_point_unchanged() {
    let refused = "Received ClickHouse exception, code: 202, server response: Code: 202. DB::Exception: Too many \
                   simultaneous queries for user telemetry_reader. (TOO_MANY_SIMULTANEOUS_QUERIES)";
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Fail(
            refused.into(),
            ReadErrorClass::Server { code: 202 },
        )],
    );
    let outcome = world.check();
    assert_eq!(outcome.outcome, "held");
    // 1, 2, 4, 8, 15, 15 s (×1.0 at random 0.5) reach exactly 45 s; the next would pass it.
    assert_eq!(
        *world.host.slept.lock().unwrap(),
        vec![1.0, 2.0, 4.0, 8.0, 15.0, 15.0]
    );
    assert_eq!(world.reader.condition_reads(), 7);
    let monitor = world.monitor().unwrap();
    assert_eq!(
        cells(&monitor, "next_eval_at").time(),
        Some(t("2026-10-02T12:00:00Z"))
    );
    assert_eq!(cells(&monitor, "attempts").int(), Some(0));
    assert_eq!(cells(&monitor, "claimed_at"), &Cell::Null);
    assert!(world.firings().is_empty());
    assert_eq!(world.lines("monitor_evaluator.check_held").len(), 1);
}

#[test]
fn a_monitor_disabled_while_its_query_ran_is_dropped_with_only_its_lease_cleared() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.store.fail_next("write_guard");
    let busy = world.check();
    // The guard was busy once and taken on the retry.
    assert_eq!(busy.outcome, "completed");
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.store.edit(|tables| {
        struct_monitors_test_store::set(
            &mut tables.rows_mut("monitors")[0],
            "enabled",
            Cell::Bool(false),
        );
    });
    // A disabled monitor still holds its claim here: the claim helper ignores `enabled`.
    let outcome = world.check();
    assert_eq!(outcome.outcome, "dropped");
    let monitor = world.monitor().unwrap();
    assert_eq!(
        cells(&monitor, "next_eval_at").time(),
        Some(t("2026-10-02T12:00:00Z"))
    );
    assert_eq!(cells(&monitor, "lease_token"), &Cell::Null);
    assert!(world.firings().is_empty());
}

#[test]
fn a_failed_lifecycle_reread_discards_the_evaluation_and_logs_the_store_error() {
    let due = "2026-10-02T12:00:00Z";
    let answers = vec![Answer::Value(Some(25.0))];
    let world = World::new(MonitorSpec::default(), due, answers);
    let store = Interleaved::new(&world.store).before(
        "get_monitor",
        Box::pin(async { world.store.fail_next("check_lifecycle") }),
    );
    let now = plus(t(due), 150);
    let outcome = world.check_on(&store, now, &|_, _| {}).unwrap();
    assert_eq!(outcome.outcome, "lifecycle_refused");
    assert_eq!(outcome.refusal.as_deref(), Some("lifecycle_unavailable"));
    assert_skipped(&world, "lifecycle_unavailable");
    assert_eq!(world.reader.condition_reads(), 1);
    assert!(world.firings().is_empty());
    assert_eq!(
        *world.signals.exceptions.lock().unwrap(),
        vec![(
            texts::LIFECYCLE_FAILED.to_string(),
            "OperationalError: injected failure of check_lifecycle".to_string()
        )]
    );
}

#[test]
fn a_paused_lifecycle_is_refused_and_looked_at_again_in_a_minute() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.store.set_lifecycle(CheckLifecycle::Paused);
    let outcome = world.check();
    assert_eq!(outcome.outcome, "lifecycle_refused");
    assert_eq!(outcome.refusal.as_deref(), Some("lifecycle_paused"));
    assert_skipped(&world, "lifecycle_paused");
    let monitor = world.monitor().unwrap();
    assert_eq!(
        cells(&monitor, "next_eval_at").time(),
        Some(t("2026-10-02T12:03:30Z"))
    );
    assert_eq!(world.reader.condition_reads(), 0);
}

#[test]
fn a_takeover_during_the_query_writes_nothing() {
    // The first fenced write is refused and nothing after it is asked.
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    let claimed = world.claim();
    world.store.edit(|tables| {
        struct_monitors_test_store::set(
            &mut tables.rows_mut("monitors")[0],
            "lease_token",
            Cell::Uuid("other".into()),
        );
    });
    let bound = world.bound();
    let runner = struct_monitors::CheckRunner {
        store: &world.store,
        reader: &world.reader,
        host: &bound,
        signals: &world.signals,
        parser: std::sync::Arc::new(trees()),
        caches: &world.caches,
        config: struct_monitors::CheckConfig::default(),
    };
    let alive = || true;
    let hand_over = |_: &str, _: &[String]| {};
    let outcome =
        block_on(runner.run(INSTALLATION, &claimed, &alive, None, None, &hand_over)).unwrap();
    assert_eq!(outcome.outcome, "refused");
    assert_eq!(outcome.refusal.as_deref(), Some("lease_lost"));
    assert!(world.firings().is_empty());
    assert_eq!(world.lines("monitor.check_write_refused").len(), 1);
}

#[test]
fn a_template_whose_form_does_not_expand_records_a_definition_error_without_a_read() {
    let world = World::new(MonitorSpec::default(), "2026-10-02T12:00:00Z", Vec::new());
    world.store.edit(|tables| {
        let row = &mut tables.rows_mut("monitors")[0];
        struct_monitors_test_store::set(row, "source_type", Cell::Text("template".into()));
        struct_monitors_test_store::set(
            row,
            "source_config",
            Cell::Json(json(r#"{"template_id":"no_such_template","params":{}}"#)),
        );
    });
    let outcome = world.check();
    assert_eq!(outcome.outcome, "completed");
    assert!(world.reader.reads.lock().unwrap().is_empty());
    let firings = world.firings();
    assert_eq!(firings.len(), 1);
    assert_eq!(cells(&firings[0], "state").text(), Some("evaluation_error"));
    let details = match cells(&firings[0], "evaluation_details") {
        Cell::Json(j) => j.clone(),
        other => panic!("{other:?}"),
    };
    let error = details
        .get("evaluation_error")
        .and_then(|e| e.as_str())
        .unwrap_or_default()
        .to_string();
    assert!(
        error.starts_with("Monitor definition does not compile: "),
        "{error}"
    );
}

/// An each-new-row monitor whose read answers one new row with `attributes` as its `LogAttributes`.
fn each_new_row_world(attributes: struct_ql::value::RowValue) -> World {
    use struct_ql::value::{Row as ChRow, RowValue};

    let world = World::new(MonitorSpec::default(), "2026-10-02T12:00:00Z", Vec::new());
    world.store.edit(|tables| {
        let row = &mut tables.rows_mut("monitors")[0];
        struct_monitors_test_store::set(
            row,
            "source_config",
            Cell::Json(json(
                r#"{"condition":{"version":"struct-condition/1","kind":"monitor","mode":"each_new_row",
                    "queries":[{"name":"N","signal":"logs","aggregation":"count()","filter":"service.name = 'svc'"}],
                    "window":"5m","cadence":"5m","detect":{"kind":"threshold","on":"N","op":">","value":0}},
                    "preset":null}"#,
            )),
        );
    });
    // The IngestedAt status, which the first check reads and the process keeps once it is ready.
    let ready = ChRow::new(vec![
        ("ready".into(), RowValue::Int(1)),
        ("parts_without_column".into(), RowValue::Int(0)),
        ("parts_visible".into(), RowValue::Int(4)),
    ]);
    world.reader.push(Answer::Rows(vec![ready]));
    world.reader.push(new_row_answer(0, attributes));
    world
}

/// The answer to an each-new-row check's rows read: one new row with `attributes` as its
/// `LogAttributes`, the `n`th, one cadence after the one before it.
fn new_row_answer(n: i64, attributes: struct_ql::value::RowValue) -> Answer {
    use struct_ql::value::{Row as ChRow, RowValue};

    let text = |s: &str| RowValue::Str(s.into());
    let new_row = ChRow::new(vec![
        (
            "Timestamp".into(),
            RowValue::DateTime(plus(t("2026-10-02T11:57:55Z"), 300 * n)),
        ),
        (
            "ingested".into(),
            RowValue::DateTime(plus(t("2026-10-02T11:58:00Z"), 300 * n)),
        ),
        ("ServiceName".into(), text("svc")),
        ("SeverityText".into(), text("ERROR")),
        ("Body".into(), text("payment failed")),
        ("TraceId".into(), text("")),
        ("SpanId".into(), text("")),
        ("LogAttributes".into(), attributes),
        ("h".into(), text(&format!("{:016x}", n + 1))),
    ]);
    Answer::Rows(vec![new_row])
}

/// The next checks of `world` read only `answer` (the reader repeats its last answer).
fn answer_next_reads(world: &World, answer: Answer) {
    *world.reader.answers.lock().unwrap() = vec![answer];
}

/// The each-new-row check `world` just ran failed with `error` and wrote no batch: no firing for its
/// rows, no message, no cursor (the next check reads the same rows again), and its due point moved
/// as after any failed check, its lease given back.
fn failed_with_no_batch(world: &World, outcome: &CheckOutcome, error: &str) {
    assert_eq!(outcome.outcome, "completed");
    assert_eq!(world.reader.condition_reads(), 2); // the IngestedAt status, the new rows
    assert!(world
        .firings()
        .iter()
        .all(|f| cells(f, "state").text() == Some("evaluation_error")));
    assert!(world.deliveries().is_empty());
    assert!(world.store.dump().rows("monitor_row_cursors").is_empty());
    let monitor = world.monitor().unwrap();
    assert_eq!(cells(&monitor, "last_check_error").text(), Some(error));
    assert_eq!(cells(&monitor, "failed_checks_in_a_row").int(), Some(1));
    assert_eq!(
        cells(&monitor, "next_eval_at").time(),
        Some(t("2026-10-02T12:05:00Z"))
    );
    assert_eq!(cells(&monitor, "lease_token"), &Cell::Null);
}

/// The reader expects `otel_logs.LogAttributes` to be a map. If the column changes type,
/// struct-ql returns `Refusal::Invalid` and the check fails before any batch is written.
#[test]
fn a_new_row_whose_log_attributes_are_not_a_map_fails_the_check_with_no_batch() {
    let world = each_new_row_world(struct_ql::value::RowValue::Str("http.route=/pay".into()));
    let outcome = world.check();
    failed_with_no_batch(
        &world,
        &outcome,
        "Struct can't check this monitor yet: its check stopped on something Struct doesn't handle yet (a new \
         row's LogAttributes isn't what the read selects)",
    );
}

/// A new row with a value the batch's firing can't keep (Python's `json.dumps` raises on a `Decimal`, a
/// `datetime` or a non-finite float): the check fails, saying so, before its write phase writes anything.
#[test]
fn a_new_row_with_a_value_its_alert_cant_store_fails_the_check_with_no_batch() {
    use struct_ql::value::RowValue;

    let world = each_new_row_world(RowValue::Map(vec![(
        "paid_at".into(),
        RowValue::DateTime(t("2026-10-02T11:57:00Z")),
    )]));
    let outcome = world.check();
    failed_with_no_batch(
        &world,
        &outcome,
        &struct_monitors::monitor_evaluation_service::unstorable_new_row_error(),
    );
}

/// Ten open batches hold an each-new-row monitor's next rows back. A row with a value its alert can't
/// store fails the check all the same, as it is found with the check's outcome, before the write phase:
/// the open batches stay as they were, offered no further message, and no batch or cursor is written.
/// Once its rows can be stored, the next check holds them back as before and succeeds.
#[test]
fn a_new_row_its_alert_cant_store_fails_the_check_even_while_open_batches_hold_rows_back() {
    use struct_ql::value::RowValue;

    let world = each_new_row_world(RowValue::Map(Vec::new()));
    world.check();
    for n in 1..10 {
        answer_next_reads(&world, new_row_answer(n, RowValue::Map(Vec::new())));
        world.check();
    }
    let open = |world: &World| {
        world
            .firings()
            .iter()
            .filter(|f| cells(f, "state").text() == Some("firing"))
            .count()
    };
    assert_eq!(open(&world), 10);
    let cursors = world.store.dump().rows("monitor_row_cursors").to_vec();
    let deliveries = world.deliveries().len();
    answer_next_reads(
        &world,
        new_row_answer(
            10,
            RowValue::Map(vec![("payload".into(), RowValue::Bytes(vec![0xff]))]),
        ),
    );
    let outcome = world.check();
    assert_eq!(outcome.outcome, "completed");
    let monitor = world.monitor().unwrap();
    assert_eq!(
        cells(&monitor, "last_check_error").text(),
        Some(struct_monitors::monitor_evaluation_service::unstorable_new_row_error().as_str())
    );
    assert_eq!(cells(&monitor, "failed_checks_in_a_row").int(), Some(1));
    assert_eq!(open(&world), 10);
    assert_eq!(
        world.store.dump().rows("monitor_row_cursors").to_vec(),
        cursors
    );
    assert_eq!(world.deliveries().len(), deliveries);

    // Once its rows can be stored, the next check holds them back as before, and succeeds.
    answer_next_reads(&world, new_row_answer(10, RowValue::Map(Vec::new())));
    let outcome = world.check();
    assert_eq!(outcome.outcome, "completed");
    let monitor = world.monitor().unwrap();
    assert_eq!(cells(&monitor, "failed_checks_in_a_row").int(), Some(0));
    assert_eq!(cells(&monitor, "last_check_error"), &Cell::Null);
    assert_eq!(world.lines("monitor.row_batch_held ").len(), 1);
    assert_eq!(open(&world), 10);
}

#[test]
fn a_point_older_than_the_horizon_is_skipped_to_the_first_point_inside_it() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(1.0))],
    );
    let outcome = world.check_at(t("2026-10-03T13:00:00Z")).unwrap();
    assert_eq!(outcome.outcome, "horizon_skipped");
    let monitor = world.monitor().unwrap();
    assert_eq!(
        cells(&monitor, "next_eval_at").time(),
        Some(t("2026-10-02T13:00:00Z"))
    );
    assert_eq!(world.reader.condition_reads(), 0);
}

#[test]
fn monitor_check_probes_late_arrivals_and_classifies_cutover_errors() {
    use struct_monitors::reader::{ReadAnswer, ReadErrorClass, ReadFailure};
    use struct_ql::value::RowValue;
    use struct_ql::{Row as ChRow, Timestamp};

    let ts = |s: &str| RowValue::DateTime(Timestamp::parse_iso(s).unwrap());
    let row = |cols: &[(&str, RowValue)]| {
        ChRow::new(
            cols.iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    };
    let refreshes = vec![
        row(&[
            ("view", RowValue::Str("span_metrics_1m_refresh".into())),
            ("covered_until", ts("2026-10-02T12:00:00Z")),
            ("last_success_time", ts("2026-10-02T12:00:30Z")),
        ]),
        row(&[
            ("view", RowValue::Str("span_metrics_1m_sweep".into())),
            ("covered_until", RowValue::Null),
            ("last_success_time", ts("2026-10-02T11:05:00Z")),
        ]),
    ];
    let changes = vec![row(&[
        ("RollupFamily", RowValue::Str("span_metrics".into())),
        (
            "Dimension",
            RowValue::Str("struct.capture.completion".into()),
        ),
        ("Since", ts("2026-01-01T00:00:00Z")),
    ])];
    let cutovers = vec![row(&[
        ("RawTable", RowValue::Str("otel_traces".into())),
        ("Since", ts("2026-01-01T00:00:00Z")),
    ])];

    // 1. Non-empty arrival bounds: monitor check probes traces_ingested_at and splits dirty minute.
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![
            Answer::Rows(vec![row(&[
                ("minute", ts("2026-10-02T11:57:00Z")),
                ("latest", ts("2026-10-02T12:00:10Z")),
            ])]),
            Answer::Value(Some(10.0)),
        ],
    );
    *world.reader.catalog_answers.lock().unwrap() = Some(vec![
        ReadAnswer::Rows(Vec::new()),
        ReadAnswer::Rows(refreshes.clone()),
        ReadAnswer::Rows(changes.clone()),
        ReadAnswer::Rows(cutovers),
    ]);
    assert_eq!(world.check().outcome, "completed");
    let sqls: Vec<String> = world
        .reader
        .reads
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.sql.clone())
        .collect();
    assert!(sqls.iter().any(|s| s.contains("FROM traces_ingested_at")));
    assert!(sqls
        .iter()
        .any(|s| s.contains("FROM span_metrics_1m") && s.contains("FROM traces")));

    // 2. Missing ingested_at_cutovers (code 60): keeps R1 without running a probe.
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(10.0))],
    );
    *world.reader.catalog_answers.lock().unwrap() = Some(vec![
        ReadAnswer::Rows(Vec::new()),
        ReadAnswer::Rows(refreshes.clone()),
        ReadAnswer::Rows(changes.clone()),
        ReadAnswer::Failed(ReadFailure {
            type_name: "DatabaseError".into(),
            message: "Code: 60. DB::Exception: Table default.ingested_at_cutovers does not exist. (UNKNOWN_TABLE)".into(),
            class: ReadErrorClass::Other,
            sent: true,
        }),
    ]);
    assert_eq!(world.check().outcome, "completed");
    let sqls: Vec<String> = world
        .reader
        .reads
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.sql.clone())
        .collect();
    assert!(!sqls.iter().any(|s| s.contains("FROM traces_ingested_at")));
    assert!(sqls.iter().any(|s| s.contains("FROM span_metrics_1m")));

    // 3. ACCESS_DENIED (code 497) on ingested_at_cutovers: fails closed to raw rows.
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(10.0))],
    );
    *world.reader.catalog_answers.lock().unwrap() = Some(vec![
        ReadAnswer::Rows(Vec::new()),
        ReadAnswer::Rows(refreshes),
        ReadAnswer::Rows(changes),
        ReadAnswer::Failed(ReadFailure {
            type_name: "DatabaseError".into(),
            message: "Code: 497. DB::Exception: Not enough privileges. (ACCESS_DENIED)".into(),
            class: ReadErrorClass::Other,
            sent: true,
        }),
    ]);
    assert_eq!(world.check().outcome, "completed");
    let sqls: Vec<String> = world
        .reader
        .reads
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.sql.clone())
        .collect();
    assert!(!sqls.iter().any(|s| s.contains("FROM span_metrics_1m")));
    assert!(sqls.iter().any(|s| s.contains("FROM traces WHERE")));
}
