//! What this build can't run. `not_ported_before_reading` names it without a read (for the
//! save-time check), held to the check itself: for each monitor the function's answer is
//! what the check fails on. Such a check is a failed check like any other: its error says what isn't
//! supported, its due point moves, its lease is given back, and its third in a row opens a can't-check
//! episode that is Struct's to fix, which the first check after an edit that drops it closes. What its
//! text alone decides fails before any read.

mod support;

use std::sync::Arc;

use struct_monitors::check_runner::{CheckConfig, CheckOutcome, CheckRunner};
use struct_monitors::monitor_activities::CheckFailure;
use struct_monitors::monitor_conditions::{not_ported, unsupported_error, UNSUPPORTED};
use struct_monitors::monitor_evaluation_service::not_ported_before_reading;
use struct_monitors::store::MonitorStore;
use struct_monitors_test_store::{Cell, Row};
use struct_ql::{Parser, TextParser, Trees};
use support::*;

const DUE: &str = "2026-10-22T09:00:00Z";

fn world_with(source_type: &str, source_config: &str, threshold: &str) -> World {
    let world = World::new(MonitorSpec::default(), DUE, vec![Answer::Value(Some(25.0))]);
    world.store.edit(|tables| {
        let row = &mut tables.rows_mut("monitors")[0];
        struct_monitors_test_store::set(row, "source_type", Cell::Text(source_type.into()));
        struct_monitors_test_store::set(row, "source_config", Cell::Json(json(source_config)));
        struct_monitors_test_store::set(row, "threshold", Cell::Json(json(threshold)));
    });
    world
}

fn condition(document: &str) -> String {
    format!(r#"{{"condition":{document},"preset":null}}"#)
}

/// A condition with a trace operator, which this build can't run.
fn trace_operators() -> World {
    world_with(
        "condition",
        &condition(
            r#"{"kind":"monitor","version":"struct-condition/1","window":"15m","cadence":"5m",
                "queries":[{"name":"A","signal":"traces","aggregation":"count()"},
                           {"name":"B","signal":"traces","aggregation":"count()"}],
                "traceOperators":[{"name":"T","expression":"A -> B","aggregation":"count()"}],
                "detect":{"kind":"threshold","on":"B","op":">","value":1}}"#,
        ),
        r#"{"comparator":"gt","value":1}"#,
    )
}

/// The check of the monitor's due point, with `parser`, 150 s after it, and the function's answer for
/// the same monitor before it, as its refusal is named (`not_ported`); a check it refuses records that
/// refusal as `unsupported_error` words it.
fn both(world: &World, parser: Arc<dyn Parser>) -> (Option<String>, CheckOutcome) {
    let (answer, outcome) = both_or_raised(world, parser);
    (answer, outcome.unwrap())
}

/// [`both`], the check's exception included.
fn both_or_raised(
    world: &World,
    parser: Arc<dyn Parser>,
) -> (Option<String>, Result<CheckOutcome, CheckFailure>) {
    let monitor = block_on(world.store.get_monitor("m1")).unwrap().unwrap();
    let due = cells(&world.monitor().unwrap(), "next_eval_at")
        .time()
        .unwrap();
    world.host.set(plus(due, 150));
    let scope = struct_ql::scope::ReadScope::single("struct");
    *world.host.read_scope.lock().unwrap() = Some(scope.clone());
    let refusal = not_ported_before_reading(&monitor, &parser, &world.host);
    let bound = struct_monitors::Installed::new(&world.host, scope);
    world.store.set_db_now(plus(due, 150));
    let claimed = world.claim();
    let runner = CheckRunner {
        store: &world.store,
        reader: &world.reader,
        host: &bound,
        signals: &world.signals,
        parser,
        caches: &world.caches,
        config: CheckConfig::default(),
    };
    let alive = || true;
    let hand_over = |_: &str, _: &[String]| {};
    let outcome = block_on(runner.run(INSTALLATION, &claimed, &alive, None, None, &hand_over));
    // The save-time check quotes the refusal as the check words it: the check's error, word for word.
    if let Some(refusal) = &refusal {
        let monitor = world.monitor().unwrap();
        assert_eq!(
            cells(&monitor, "last_check_error").text(),
            Some(unsupported_error(refusal).as_str())
        );
    }
    (refusal.map(|refusal| not_ported(&refusal)), outcome)
}

fn reads(world: &World) -> usize {
    world.reader.reads.lock().unwrap().len()
}

/// The check `world` just ran failed, as any failed check does: completed, with `error` as the
/// monitor's last error, its due point moved on a cadence (`due` was the point it checked) and its
/// lease given back.
fn failed_as_any_check(world: &World, outcome: &CheckOutcome, due: &str, error: &str) -> Row {
    assert_eq!(outcome.outcome, "completed");
    let monitor = world.monitor().unwrap();
    assert_eq!(cells(&monitor, "last_check_error").text(), Some(error));
    assert_eq!(
        cells(&monitor, "next_eval_at").time(),
        Some(plus(t(due), 300))
    );
    assert_eq!(cells(&monitor, "lease_token"), &Cell::Null);
    monitor
}

#[test]
fn trace_operators_fail_the_check_before_any_read() {
    let world = trace_operators();
    let (answer, outcome) = both(&world, TextParser::shared());
    assert_eq!(
        answer.as_deref(),
        Some(
            "struct-ql: not supported by struct-ql yet: trace operators (decoding parses them, and their parser \
             isn't ported)"
        )
    );
    let monitor = failed_as_any_check(
        &world,
        &outcome,
        DUE,
        "Struct can't check this monitor yet: it uses trace operators, which Struct doesn't support yet",
    );
    assert_eq!(cells(&monitor, "failed_checks_in_a_row").int(), Some(1));
    assert_eq!(reads(&world), 0);
}

#[test]
fn a_text_the_parser_has_no_answer_for_fails_the_check_before_any_read() {
    let world = world_with(
        "condition",
        &condition(
            r#"{"version":"struct-condition/1","kind":"monitor","window":"5m","cadence":"5m",
                "queries":[{"name":"A","signal":"traces","filter":"service.name = 'svc'","aggregation":"count()"}],
                "detect":{"kind":"threshold","on":"A","op":">","value":10}}"#,
        ),
        r#"{"comparator":"gt","value":10}"#,
    );
    let (answer, outcome) = both(&world, Arc::new(Trees::new()));
    assert_eq!(
        answer.as_deref(),
        Some(r#"struct-ql: no parsed filter for "service.name = 'svc'""#)
    );
    failed_as_any_check(
        &world,
        &outcome,
        DUE,
        r#"Struct can't check this monitor yet: its filter "service.name = 'svc'" is one Struct can't read yet"#,
    );
    assert_eq!(reads(&world), 0);
}

#[test]
fn a_named_set_the_host_cant_answer_fails_the_check_as_the_function_says() {
    // The deprecated-model preset on a date outside the exported timeline: the host answers no members.
    let world = world_with(
        "template",
        r#"{"template_id":"deprecated_model_usage"}"#,
        r#"{"comparator":"gt","value":5}"#,
    );
    let (answer, outcome) = both(&world, TextParser::shared());
    assert_eq!(
        answer.as_deref(),
        Some("struct-ql: invalid input: the members of named set 'deprecated_models' weren't supplied")
    );
    failed_as_any_check(
        &world,
        &outcome,
        DUE,
        "Struct can't check this monitor yet: its check stopped on something Struct doesn't handle yet (the \
         members of named set 'deprecated_models' weren't supplied)",
    );
}

/// Checked again at its cadence, it fails each time, and the third failed check in a row opens its
/// can't-check episode, whose error says what isn't supported and whose fix is Struct's: the
/// `monitor.cant_check` line Struct's on-call is paged from says `cause=struct`, and the episode's
/// page goes to the dispatcher, which tells nobody at the installation.
#[test]
fn checked_again_at_its_cadence_its_third_failure_opens_an_episode_that_is_structs_to_fix() {
    let world = trace_operators();
    let mut due = t(DUE);
    for round in 1..=3 {
        let (_, outcome) = both(&world, TextParser::shared());
        let monitor = world.monitor().unwrap();
        assert_eq!(outcome.outcome, "completed", "round {round}");
        assert_eq!(cells(&monitor, "failed_checks_in_a_row").int(), Some(round));
        due = plus(due, 300);
        assert_eq!(cells(&monitor, "next_eval_at").time(), Some(due));
        assert_eq!(cells(&monitor, "lease_token"), &Cell::Null);
    }
    assert_eq!(reads(&world), 0);
    let episodes: Vec<Row> = world
        .firings()
        .into_iter()
        .filter(|f| cells(f, "state").text() == Some("unhealthy"))
        .collect();
    assert_eq!(episodes.len(), 1);
    let error = cells(&episodes[0], "evaluation_details")
        .json()
        .and_then(|d| d.get("unhealthy").and_then(|u| u.get("error")).cloned())
        .and_then(|e| e.as_str().map(str::to_string))
        .unwrap();
    assert!(
        error.starts_with(UNSUPPORTED) && error.contains("trace operators"),
        "{error}"
    );
    let cant_check = world.lines("monitor.cant_check ");
    assert_eq!(cant_check.len(), 1);
    assert!(
        cant_check[0].contains(" cause=struct "),
        "{}",
        cant_check[0]
    );
    assert_eq!(world.lines("monitor.unhealthy ").len(), 1);
    assert!(world
        .deliveries()
        .iter()
        .any(|d| cells(d, "firing_id") == cells(&episodes[0], "id")
            && cells(d, "action").text() == Some("DISPATCH_FIRING")));
}

#[test]
fn edited_to_drop_the_trace_operator_its_next_check_closes_the_episode() {
    let world = trace_operators();
    for _ in 1..=3 {
        both(&world, TextParser::shared());
    }
    let episode = world
        .firings()
        .into_iter()
        .find(|f| cells(f, "state").text() == Some("unhealthy"))
        .unwrap();
    // Edited into the default monitor: one traces query, which this build runs.
    let edited = monitor_row(&MonitorSpec::default(), t(DUE));
    world.store.edit(|tables| {
        let row = &mut tables.rows_mut("monitors")[0];
        for column in ["source_type", "source_config", "threshold"] {
            struct_monitors_test_store::set(row, column, cells(&edited, column).clone());
        }
    });
    let (answer, outcome) = both(&world, TextParser::shared());
    assert_eq!(answer, None);
    assert_eq!(outcome.outcome, "completed");
    assert!(reads(&world) > 0, "the edited monitor's check reads");
    let monitor = world.monitor().unwrap();
    assert_eq!(cells(&monitor, "failed_checks_in_a_row").int(), Some(0));
    assert_eq!(cells(&monitor, "last_check_error"), &Cell::Null);
    let closed = world
        .firings()
        .into_iter()
        .find(|f| cells(f, "id") == cells(&episode, "id"))
        .unwrap();
    assert_eq!(cells(&closed, "state").text(), Some("resolved"));
    assert!(!cells(&closed, "ended_at").is_null());
    assert_eq!(world.lines("monitor.cant_check_closed ").len(), 1);
}

#[test]
fn a_monitor_the_check_runs_or_fails_as_python_does_is_not_refused() {
    // A threshold the check reads and decides.
    let runs = World::new(MonitorSpec::default(), DUE, vec![Answer::Value(Some(25.0))]);
    let (answer, outcome) = both(&runs, TextParser::shared());
    assert_eq!((answer, outcome.outcome.as_str()), (None, "completed"));
    assert_eq!(runs.reader.condition_reads(), 1);
    // A source that doesn't decode, and a text check that fails (a traces query with no aggregation):
    // `Monitor definition does not compile: ...`, recorded before any read, never a refusal.
    for (config, error) in [
        (
            r#"{"condition":null,"preset":null}"#,
            "Monitor definition does not compile: sourceConfig.condition: missing",
        ),
        (
            &condition(
                r#"{"version":"struct-condition/1","kind":"monitor","window":"5m","cadence":"5m",
                    "queries":[{"name":"A","signal":"traces"}],
                    "detect":{"kind":"threshold","on":"A","op":">","value":10}}"#,
            ),
            "Monitor definition does not compile: queries[A].aggregation: traces and logs queries need an aggregation",
        ),
    ] {
        let world = world_with("condition", config, r#"{"comparator":"gt","value":10}"#);
        let (answer, outcome) = both(&world, TextParser::shared());
        assert_eq!((answer, outcome.outcome.as_str()), (None, "completed"));
        assert_eq!(reads(&world), 0, "{config}");
        let errors: Vec<String> = world
            .firings()
            .iter()
            .filter_map(|f| {
                cells(f, "evaluation_details")
                    .json()
                    .and_then(|d| d.get("evaluation_error").cloned())
                    .and_then(|e| e.as_str().map(str::to_string))
            })
            .collect();
        assert_eq!(errors.len(), 1, "{config}: {errors:?}");
        assert!(errors[0].starts_with(error), "{}", errors[0]);
    }
    // A template whose parameters' second item isn't a pair: Python's `dict()` raises ValueError,
    // which the check doesn't catch (only `ConditionSourceError` is a definition error), so the
    // exception leaves the check before any read or write. This is not a refusal.
    let world = world_with(
        "template",
        r#"{"template_id":"llm_error_rate","params":[["provider","openai"],["model"]]}"#,
        r#"{"comparator":"gt","value":0.2}"#,
    );
    let (answer, outcome) = both_or_raised(&world, TextParser::shared());
    assert_eq!(answer, None);
    assert_eq!(
        outcome,
        Err(CheckFailure::Raised(
            "ValueError: dictionary update sequence element #1 has length 1; 2 is required".into()
        ))
    );
    assert_eq!(reads(&world), 0);
    assert!(world.firings().is_empty());
}

/// A stored link Python's `urlsplit` refuses (struct-ql's `presentation::urlsplit_accepts`): a
/// bracket in the user name before an ordinary host, or a user name with a character whose NFKC
/// form holds a URL delimiter (U+2100 is `a/c`). Validation rejects these links when admitting a
/// condition. For previously stored links, record a definition error before any read, write the
/// `evaluation_error` row, the failed check counted, the due point moved on the cadence and the
/// lease given back; never a refusal. A bracketed user name before a bracketed IPv6 host, or before
/// a host that reads as an IPvFuture address, is a link `urlsplit` takes: that monitor checks as
/// before.
#[test]
fn a_stored_link_urlsplit_refuses_fails_the_check_before_any_read() {
    let with_link = |url: &str| {
        world_with(
            "condition",
            &condition(&format!(
                r#"{{"version":"struct-condition/1","kind":"monitor","window":"5m","cadence":"5m",
                    "queries":[{{"name":"A","signal":"traces","aggregation":"count()"}}],
                    "detect":{{"kind":"threshold","on":"A","op":">","value":10}},
                    "presentation":{{"headline":"{{A}} calls",
                                     "links":[{{"label":"Runbook","url":"{url}"}}]}}}}"#
            )),
            r#"{"comparator":"gt","value":10}"#,
        )
    };
    let refused = "Monitor definition does not compile: presentation.links[0].url: link url must \
                   be an http:// or https:// URL with a host; use a full URL such as \
                   https://example.com/runbook";
    // The JSON escape `\u2100` is the character U+2100 in the stored document.
    for url in [
        r"https://[a]@example.com/runbook",
        r"https://\u2100@example.com/runbook",
    ] {
        let world = with_link(url);
        let (answer, outcome) = both(&world, TextParser::shared());
        assert_eq!(answer, None, "{url}");
        let monitor = failed_as_any_check(&world, &outcome, DUE, refused);
        assert_eq!(
            cells(&monitor, "failed_checks_in_a_row").int(),
            Some(1),
            "{url}"
        );
        assert_eq!(reads(&world), 0, "{url}");
        let firings = world.firings();
        assert_eq!(firings.len(), 1, "{url}");
        assert_eq!(
            cells(&firings[0], "state").text(),
            Some("evaluation_error"),
            "{url}"
        );
        let error = cells(&firings[0], "evaluation_details")
            .json()
            .and_then(|d| d.get("evaluation_error").cloned())
            .and_then(|e| e.as_str().map(str::to_string));
        assert_eq!(error.as_deref(), Some(refused), "{url}");
    }
    for url in [
        r"https://[a]@[::1]:8080/runbook",
        r"https://[a]@v1.example.com/runbook",
    ] {
        let world = with_link(url);
        let (answer, outcome) = both(&world, TextParser::shared());
        assert_eq!(
            (answer, outcome.outcome.as_str()),
            (None, "completed"),
            "{url}"
        );
        assert_eq!(world.reader.condition_reads(), 1, "{url}");
        let monitor = world.monitor().unwrap();
        assert_eq!(cells(&monitor, "last_check_error"), &Cell::Null, "{url}");
        assert_eq!(
            cells(&monitor, "failed_checks_in_a_row").int(),
            Some(0),
            "{url}"
        );
    }
}
