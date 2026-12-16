//! [`Reader::evaluation_cost`] opens once per evaluation attempt and ends before a capacity wait
//! or write phase. Only raised errors supply error text. An ordinary failed outcome has no
//! exception, and a check that skips evaluation opens no scope.
//!
//! [`Reader::evaluation_cost`]: struct_monitors::reader::Reader::evaluation_cost

mod support;

use struct_monitors::reader::ReadErrorClass;
use struct_monitors::store::CheckLifecycle;
use struct_monitors_test_store::Cell;
use support::*;

const DUE: &str = "2026-10-02T12:00:00Z";

/// A journal of the reader's scopes and reads, and the host's sleeps and write slots.
fn journaled(world: &World) -> Journal {
    let journal = Journal::default();
    world.host.journal_into(&journal);
    world.reader.journal_into(&journal);
    journal
}

fn notes(journal: &Journal) -> Vec<String> {
    journal.lock().unwrap().clone()
}

#[test]
fn an_evaluation_has_one_cost_scope_around_its_reads_ended_before_the_write_phase() {
    let world = World::new(MonitorSpec::default(), DUE, vec![Answer::Value(Some(25.0))]);
    let journal = journaled(&world);
    assert_eq!(world.check().outcome, "completed");
    let notes = notes(&journal);
    let begins = notes
        .iter()
        .position(|note| note == "evaluation m1 begins")
        .unwrap();
    let ends = notes
        .iter()
        .position(|note| note == "evaluation ends")
        .unwrap();
    let slot = notes
        .iter()
        .position(|note| note == "write_slot begins")
        .unwrap();
    assert!(begins < ends && ends < slot, "{notes:?}");
    // Every read of the check is the evaluation's.
    assert!(notes[begins + 1..ends].iter().all(|note| note == "read"));
    assert_eq!(
        notes.iter().filter(|note| *note == "read").count(),
        ends - begins - 1
    );
    assert_eq!(
        notes
            .iter()
            .filter(|note| note.starts_with("evaluation"))
            .count(),
        2,
        "{notes:?}"
    );
}

#[test]
fn each_try_of_a_held_query_is_its_own_evaluation_ended_before_the_hold_waits() {
    let refused = "Received ClickHouse exception, code: 202, server response: Code: 202. DB::Exception: Too many \
                   simultaneous queries for user telemetry_reader. (TOO_MANY_SIMULTANEOUS_QUERIES)";
    let world = World::new(
        MonitorSpec::default(),
        DUE,
        vec![Answer::Fail(
            refused.into(),
            ReadErrorClass::Server { code: 202 },
        )],
    );
    let journal = journaled(&world);
    assert_eq!(world.check().outcome, "held");
    let scopes: Vec<String> = notes(&journal)
        .into_iter()
        .filter(|note| note.starts_with("evaluation") || note.starts_with("sleep"))
        .collect();
    // Seven tries (as `a_capacity_refusal_is_held_then_released_with_the_due_point_unchanged`), each
    // ended before the wait that follows it; a refusal for capacity raises nothing.
    let mut expected = Vec::new();
    for wait in ["1", "2", "4", "8", "15", "15"] {
        expected.push("evaluation m1 begins".to_string());
        expected.push("evaluation ends".to_string());
        expected.push(format!("sleep {wait}"));
    }
    expected.push("evaluation m1 begins".to_string());
    expected.push("evaluation ends".to_string());
    assert_eq!(scopes, expected);
}

#[test]
fn an_evaluation_that_raises_ends_its_scope_with_the_exception() {
    // Python's `dict()` raises ValueError on a parameter that isn't a pair, out of the evaluation
    // (tests/refusal.rs): the scope ends with that text, and nothing was read.
    let world = World::new(MonitorSpec::default(), DUE, vec![Answer::Value(Some(25.0))]);
    world.store.edit(|tables| {
        let row = &mut tables.rows_mut("monitors")[0];
        struct_monitors_test_store::set(row, "source_type", Cell::Text("template".into()));
        struct_monitors_test_store::set(
            row,
            "source_config",
            Cell::Json(json(
                r#"{"template_id":"llm_error_rate","params":[["provider","openai"],["model"]]}"#,
            )),
        );
        struct_monitors_test_store::set(
            row,
            "threshold",
            Cell::Json(json(r#"{"comparator":"gt","value":0.2}"#)),
        );
    });
    let journal = journaled(&world);
    assert!(world.check_at(plus(t(DUE), 150)).is_err());
    assert_eq!(
        notes(&journal),
        vec![
            "evaluation m1 begins".to_string(),
            "evaluation ends, raised: ValueError: dictionary update sequence element #1 has length 1; 2 \
             is required"
                .to_string(),
        ]
    );
}

#[test]
fn a_check_the_lifecycle_refuses_opens_no_scope() {
    let world = World::new(MonitorSpec::default(), DUE, vec![Answer::Value(Some(25.0))]);
    world.store.set_lifecycle(CheckLifecycle::Paused);
    let journal = journaled(&world);
    assert_eq!(world.check().outcome, "lifecycle_refused");
    assert_skipped(&world, "lifecycle_paused");
    assert!(notes(&journal).is_empty(), "{:?}", notes(&journal));
}
