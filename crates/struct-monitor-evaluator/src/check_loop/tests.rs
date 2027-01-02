use std::sync::Arc;

use chrono::{TimeZone, Utc};

use super::*;
use crate::backoff::FixedRandom;
use crate::clock::{add_seconds, ManualClock, Wall};
use crate::config::PIPELINE_EVALUATOR_RUST;
use crate::fakes::logs::Capture;
use crate::fakes::{
    FakeHeartbeats, FakeRepository, FakeState, FakeWatermark, IdleRunner, RecordingRunner,
};
use crate::model::{HeldPoint, WriteBackResult};
use crate::poll_progress::poll_overdue_error;
use crate::signals::RecordingMetrics;

const CONTEXT: &str = "example";

fn t0() -> Wall {
    Utc.with_ymd_and_hms(2026, 11, 10, 22, 0, 0)
        .single()
        .unwrap()
}

fn claimed(monitor_id: &str) -> ClaimedCheck {
    ClaimedCheck {
        monitor_id: monitor_id.to_string(),
        due_at: t0(),
        retry_eval_at: None,
        lease_token: uuid::Uuid::new_v4(),
        lease_until: add_seconds(t0(), 60.0),
        attempts: 1,
        lease_expired: false,
        cadence_seconds: Some(60),
        last_evaluated_at: None,
        poll_overdue: false,
    }
}

fn round(claimed: Vec<ClaimedCheck>, next_due_at: Option<Wall>, db_now: Wall) -> ClaimRound {
    ClaimRound {
        claimed,
        next_due_at,
        held: Vec::new(),
        held_count: 0,
        on_evaluator: true,
        db_now: Some(db_now),
        live_leases: None,
    }
}

struct Harness {
    clock: Arc<ManualClock>,
    repository: Arc<FakeRepository>,
    metrics: Arc<RecordingMetrics>,
    check_loop: Arc<CheckLoop>,
    heartbeats: Arc<FakeHeartbeats>,
}

async fn harness(
    contexts: &[&str],
    runner: Arc<dyn CheckRunner>,
    change: impl FnOnce(&mut EvaluatorConfig),
) -> Harness {
    let clock = Arc::new(ManualClock::new(t0()));
    let repository = Arc::new(FakeRepository::with_clock(clock.clone()));
    repository.with(|state| state.db_now = Some(t0()));
    let metrics = Arc::new(RecordingMetrics::default());
    let [schema] = contexts else {
        panic!("expected one installation")
    };
    let refresh = crate::fakes::ready(schema, clock.clone());
    let mut config = EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST);
    config.words = crate::fakes::WORDS;
    change(&mut config);
    let heartbeats = Arc::new(FakeHeartbeats::default());
    let check_loop = CheckLoop::for_owner(
        repository.clone(),
        runner,
        refresh.clone(),
        Arc::new(FakeWatermark::new(clock.clone(), 120.0)),
        Arc::new(config),
        clock.clone(),
        Signals::new(Some(metrics.clone()), "evaluator-a").with_words(crate::fakes::WORDS),
        refresh,
        Some(heartbeats.clone()),
    )
    .with_rng(Arc::new(FixedRandom(0.5)));
    Harness {
        clock,
        repository,
        metrics,
        check_loop,
        heartbeats,
    }
}

async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

fn probes(repository: &FakeRepository) -> Vec<bool> {
    repository.with(|state| state.claims.iter().map(|claim| claim.probe).collect())
}

fn claim_count(repository: &FakeRepository) -> usize {
    repository.with(|state| state.claims.len())
}

#[tokio::test]
async fn a_round_claims_only_in_due_contexts_and_rechecks_each_at_least_every_five_seconds() {
    let h = harness(&["alpha"], Arc::new(IdleRunner::default()), |_| {}).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![], Some(add_seconds(t0(), 30.0)), t0())].into(),
        );
    });
    h.check_loop.claim_round().await;
    let contexts: Vec<String> = h.repository.with(|state| {
        state
            .claims
            .iter()
            .map(|claim| claim.context_key.clone())
            .collect()
    });
    assert_eq!(contexts, vec!["alpha"]);
    h.clock.advance(2.0);
    h.check_loop.claim_round().await;
    assert_eq!(claim_count(&h.repository), 1);
    h.clock.advance(3.0);
    h.check_loop.claim_round().await;
    assert_eq!(claim_count(&h.repository), 2);
    assert_eq!(probes(&h.repository), vec![false, true]);
    assert!(h.check_loop.sleep_seconds() <= 5.0 + 0.2);
}

#[tokio::test]
async fn a_probe_that_finds_a_monitor_due_claims_it_at_once_in_the_same_round() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    let later = add_seconds(t0(), 30.0);
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [
                round(vec![], Some(later), t0()),
                round(vec![], Some(later), add_seconds(t0(), 5.0)),
                round(
                    vec![],
                    Some(add_seconds(t0(), 9.0)),
                    add_seconds(t0(), 10.0),
                ),
                round(vec![claimed("m_new")], Some(later), add_seconds(t0(), 10.0)),
            ]
            .into(),
        );
    });
    h.check_loop.claim_round().await;
    h.clock.advance(5.0);
    h.check_loop.claim_round().await;
    h.clock.advance(5.0);
    h.check_loop.claim_round().await;
    assert_eq!(probes(&h.repository), vec![false, true, true, false]);
    assert!(h.check_loop.running().contains(&"m_new".to_string()));
    let caught_up = WriteBackResult {
        next_eval_at: Some(add_seconds(t0(), 10.0)),
        db_now: Some(add_seconds(t0(), 10.0)),
        ..WriteBackResult::default()
    };
    h.check_loop.after_check(
        "alpha",
        Some(&CheckOutcome {
            write_back: Some(caught_up),
            ..CheckOutcome::new("ok")
        }),
    );
    h.check_loop.claim_round().await;
    assert_eq!(
        (
            probes(&h.repository).last().copied(),
            claim_count(&h.repository)
        ),
        (Some(false), 5)
    );
    runner.release.set();
    h.check_loop.wait_for_all().await;
}

#[tokio::test]
async fn a_context_with_more_due_than_was_claimed_is_claimed_again_as_soon_as_a_place_frees() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |config| config.check_places = 1).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [
                round(vec![claimed("m_1")], Some(add_seconds(t0(), -10.0)), t0()),
                round(vec![], Some(add_seconds(t0(), -10.0)), t0()),
            ]
            .into(),
        );
    });
    h.check_loop.claim_round().await;
    assert_eq!(h.check_loop.free_places(), 0);
    h.check_loop.claim_round().await;
    assert_eq!(claim_count(&h.repository), 1);
    runner.release.set();
    settle().await;
    h.check_loop.claim_round().await;
    assert_eq!(claim_count(&h.repository), 2);
    assert_eq!(
        h.check_loop.next_round_at("alpha"),
        Some(h.clock.monotonic() + 1.0)
    );
}

#[tokio::test]
async fn the_claim_holds_points_past_the_watermark_and_reports_each_once() {
    let h = harness(&["alpha"], Arc::new(IdleRunner::default()), |_| {}).await;
    let held = vec![HeldPoint {
        monitor_id: "m_1".into(),
        due_at: add_seconds(t0(), -60.0),
        waits_for_poll: false,
    }];
    h.repository.with(|state| {
        let mut first = round(vec![], Some(add_seconds(t0(), 90.0)), t0());
        first.held = held.clone();
        first.held_count = 1;
        state
            .rounds
            .insert("alpha".into(), [first.clone(), first].into());
    });
    let (logs, _guard) = Capture::install();
    h.check_loop.claim_round().await;
    assert_eq!(
        h.repository.with(|state| state.claims[0].hold_seconds),
        150.0
    );
    h.clock.advance(5.0);
    h.check_loop.claim_round().await;
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_data_delayed_total",
            &[("lag", "assumed")]
        ),
        1.0
    );
    assert_eq!(
        logs.starting("monitor.check_data_delayed"),
        vec!["monitor.check_data_delayed context=alpha monitor_id=m_1 due_at=2026-11-10T21:59:00+00:00 \
              watermark=2026-11-10T21:57:30+00:00 lag_seconds=120 lag=assumed measured_lag_seconds=none"]
    );
}

#[tokio::test]
async fn a_failed_claim_backs_off_and_reports_claims_failing() {
    let h = harness(&["alpha"], Arc::new(IdleRunner::default()), |_| {}).await;
    h.repository
        .with(|state| state.claim_error = Some("Postgres is down".into()));
    let (logs, _guard) = Capture::install();
    assert!(!h.check_loop.claim_round().await);
    assert!(!h.check_loop.claims_ok() && !h.check_loop.first_round.is_set());
    assert!(h.check_loop.next_round_at("alpha").unwrap() > h.clock.monotonic());
    assert_eq!(logs.starting("monitor_evaluator.claim_failed").len(), 1);
    h.clock.advance(0.5);
    assert!(!h.check_loop.claim_round().await && !h.check_loop.claims_ok());
    assert_eq!(h.check_loop.failures("alpha"), 1);
    h.repository.with(|state| state.claim_error = None);
    h.clock.advance(2.0);
    assert!(h.check_loop.claim_round().await);
    assert!(h.check_loop.first_round.is_set());
}

#[tokio::test]
async fn a_lost_lease_cancels_its_check_unless_it_is_writing() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    let (query, write) = (claimed("m_query"), claimed("m_write"));
    for check in [&query, &write] {
        h.repository.with(|state| {
            state
                .rounds
                .entry("alpha".into())
                .or_default()
                .push_back(round(vec![check.clone()], None, t0()));
        });
        h.check_loop.clear_next_rounds();
        h.check_loop.claim_round().await;
    }
    h.check_loop
        .lease_of("m_write")
        .unwrap()
        .update(|lease| lease.writing = true);
    settle().await;
    let (logs, _guard) = Capture::install();
    h.clock.advance(21.0);
    h.check_loop.renew_once().await;
    settle().await;
    assert_eq!(
        h.repository.with(|state| state.live_reads.clone()),
        vec![vec![query.lease_token]]
    );
    assert_eq!(runner.cancelled(), vec!["m_query"]);
    assert_eq!(h.check_loop.running(), vec!["m_write"]);
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "cancelled")]
        ),
        1.0
    );
    assert_eq!(
        logs.starting("monitor_evaluator.lease_lost"),
        vec!["monitor_evaluator.lease_lost context=alpha monitor_id=m_query: the renewal found the lease gone; \
              cancelling the check"]
    );
    runner.release.set();
    h.check_loop.wait_for("m_write").await;
}

#[tokio::test]
async fn a_renewal_keeps_a_lease_and_a_check_that_cannot_renew_is_lost_when_its_lease_would_end() {
    let _logging = Capture::install();
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    let check = claimed("m_1");
    let token = check.lease_token;
    h.repository.with(|state| {
        state
            .rounds
            .insert("alpha".into(), [round(vec![check], None, t0())].into());
        state.renewed.insert(token, add_seconds(t0(), 80.0));
    });
    h.check_loop.claim_round().await;
    settle().await;
    h.clock.advance(20.0);
    h.check_loop.renew_once().await;
    let lease = h.check_loop.lease_of("m_1").unwrap().get();
    assert_eq!(
        (lease.renewed_mono, lease.deadline),
        (h.clock.monotonic(), h.clock.monotonic() + 58.0)
    );
    h.repository
        .with(|state| state.renew_error = Some(RepoError::Failed("Postgres is down".into())));
    h.clock.advance(20.0);
    h.check_loop.renew_once().await;
    assert!(runner.cancelled().is_empty());
    h.clock.advance(38.0);
    h.check_loop.renew_once().await;
    settle().await;
    assert_eq!(runner.cancelled(), vec!["m_1"]);
    assert!(h.check_loop.running().is_empty());
}

#[tokio::test]
async fn a_renewal_refused_by_a_busy_claim_lock_loses_no_lease_until_its_deadline() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![claimed("m_1"), claimed("m_2")], None, t0())].into(),
        );
        state.renew_busy.insert("alpha".into());
    });
    h.check_loop.claim_round().await;
    settle().await;
    let deadlines = |h: &Harness| -> Vec<f64> {
        ["m_1", "m_2"]
            .iter()
            .filter_map(|id| h.check_loop.lease_of(id).map(|lease| lease.get().deadline))
            .collect()
    };
    let before = deadlines(&h);
    let (logs, _guard) = Capture::install();
    h.clock.advance(21.0);
    assert!(h.check_loop.renew_once().await);
    assert_eq!(h.repository.with(|state| state.renewals.len()), 1);
    assert_eq!(deadlines(&h), before);
    assert!(runner.cancelled().is_empty());
    assert_eq!(
        logs.starting("monitor_evaluator.renew_busy"),
        vec!["monitor_evaluator.renew_busy context=alpha checks=2: a claim holds the context's claim lock or \
              is queued for it; nothing renewed, trying again in 0.5s"]
    );
    h.clock.advance(40.0);
    assert!(!h.check_loop.renew_once().await);
    settle().await;
    assert_eq!(h.repository.with(|state| state.renewals.len()), 1);
    let mut cancelled = runner.cancelled();
    cancelled.sort();
    assert_eq!(cancelled, vec!["m_1", "m_2"]);
    assert!(h.check_loop.running().is_empty());
}

async fn one_check(
    runner: Arc<IdleRunner>,
    change: impl FnOnce(&mut FakeState),
) -> (Harness, ClaimedCheck) {
    let h = harness(&["alpha"], runner, |_| {}).await;
    let check = claimed("m_1");
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![check.clone()], None, t0())].into(),
        );
        change(state);
    });
    h.check_loop.claim_round().await;
    settle().await;
    (h, check)
}

async fn until_set(event: &Event) {
    for _ in 0..200 {
        if event.is_set() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("never set");
}

#[tokio::test]
async fn a_renewal_that_skipped_a_locked_row_loses_nothing_and_is_tried_again_sooner() {
    let runner = Arc::new(IdleRunner::default());
    let (h, check) = one_check(runner.clone(), |_| {}).await;
    let token = check.lease_token;
    h.repository.with(|state| {
        state.live.insert(token);
    });
    let deadline = h.check_loop.lease_of("m_1").unwrap().get().deadline;
    let (logs, _guard) = Capture::install();
    h.clock.advance(21.0);
    assert!(h.check_loop.renew_once().await);
    assert_eq!(
        h.repository.with(|state| state.live_reads.clone()),
        vec![vec![token]]
    );
    let lease = h.check_loop.lease_of("m_1").unwrap().get();
    assert_eq!((lease.lost, lease.deadline), (false, deadline));
    assert!(runner.cancelled().is_empty());
    assert!(logs.starting("monitor_evaluator.lease_lost").is_empty());
    let locked: Vec<(tracing::Level, String)> = logs
        .lines()
        .into_iter()
        .filter(|line| line.message.starts_with("monitor_evaluator.renew_locked"))
        .map(|line| (line.level, line.message))
        .collect();
    assert_eq!(
        locked,
        vec![(
            tracing::Level::INFO,
            "monitor_evaluator.renew_locked context=alpha checks=1: another transaction holds the row; the \
             lease is live and nothing was renewed, trying again in 0.5s"
                .to_string()
        )]
    );
    h.repository.with(|state| {
        state.renewed.insert(token, add_seconds(t0(), 120.0));
    });
    h.clock.advance(0.5);
    assert!(!h.check_loop.renew_once().await);
    let lease = h.check_loop.lease_of("m_1").unwrap().get();
    assert_eq!(
        (lease.lost, lease.deadline),
        (false, h.clock.monotonic() + 58.0)
    );
    assert_eq!(h.repository.with(|state| state.live_reads.len()), 1);
    runner.release.set();
    h.check_loop.wait_for("m_1").await;
}

#[tokio::test]
async fn a_live_read_that_fails_loses_nothing_and_the_deadline_still_cancels() {
    let runner = Arc::new(IdleRunner::default());
    let (h, _) = one_check(runner.clone(), |state| {
        state.live_error = Some("Postgres is away".into())
    })
    .await;
    let deadline = h.check_loop.lease_of("m_1").unwrap().get().deadline;
    let (logs, _guard) = Capture::install();
    h.clock.advance(21.0);
    assert!(!h.check_loop.renew_once().await);
    let lease = h.check_loop.lease_of("m_1").unwrap().get();
    assert_eq!((lease.lost, lease.deadline), (false, deadline));
    assert!(logs.starting("monitor_evaluator.lease_lost").is_empty());
    let failed = logs
        .lines()
        .into_iter()
        .find(|line| line.message.starts_with("monitor_evaluator.renew_failed"))
        .unwrap();
    assert_eq!(
        (failed.level, failed.message.as_str()),
        (
            tracing::Level::WARN,
            "monitor_evaluator.renew_failed context=alpha checks=1: could not read whether the leases a \
             renewal did not extend are live"
        )
    );
    assert_eq!(
        failed.fields,
        vec![(
            "exception.message".to_string(),
            "Postgres is away".to_string()
        )]
    );
    h.clock.advance(40.0);
    h.check_loop.enforce_deadlines();
    settle().await;
    assert_eq!(runner.cancelled(), vec!["m_1"]);
    assert_eq!(
        logs.starting("monitor_evaluator.lease_lost"),
        vec!["monitor_evaluator.lease_lost context=alpha monitor_id=m_1: its lease ran out before it could be \
              renewed; cancelling the check"]
    );
}

#[tokio::test]
async fn a_check_that_ends_or_starts_writing_while_the_live_read_runs_is_left_alone() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    let (ends, writes) = (claimed("m_ends"), claimed("m_writes"));
    let (entered, answer) = (Arc::new(Event::new()), Arc::new(Event::new()));
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![ends.clone(), writes.clone()], None, t0())].into(),
        );
        state.live_hold = Some(answer.clone());
        state.live_entered = Some(entered.clone());
    });
    h.check_loop.claim_round().await;
    settle().await;
    h.clock.advance(21.0);
    let (logs, _guard) = Capture::install();
    let pass = tokio::spawn({
        let check_loop = h.check_loop.clone();
        async move { check_loop.renew_once().await }
    });
    until_set(&entered).await;
    h.check_loop
        .lease_of("m_ends")
        .unwrap()
        .update(|lease| lease.ended = true);
    h.check_loop
        .lease_of("m_writes")
        .unwrap()
        .update(|lease| lease.writing = true);
    answer.set();
    assert!(!pass.await.unwrap());
    settle().await;
    assert_eq!(
        h.repository.with(|state| state.live_reads.clone()),
        vec![vec![ends.lease_token, writes.lease_token]]
    );
    assert!(logs.starting("monitor_evaluator.lease_lost").is_empty());
    assert!(runner.cancelled().is_empty());
    for id in ["m_ends", "m_writes"] {
        assert!(!h.check_loop.lease_of(id).unwrap().get().lost, "{id}");
    }
    runner.release.set();
    h.check_loop.wait_for_all().await;
}

#[tokio::test]
async fn a_check_that_finishes_while_the_live_read_runs_has_nothing_left_to_cancel() {
    let runner = Arc::new(IdleRunner::default());
    let (entered, answer) = (Arc::new(Event::new()), Arc::new(Event::new()));
    let (h, check) = one_check(runner.clone(), |state| {
        state.live_hold = Some(answer.clone());
        state.live_entered = Some(entered.clone());
    })
    .await;
    let token = check.lease_token;
    h.clock.advance(21.0);
    let (logs, _guard) = Capture::install();
    let pass = tokio::spawn({
        let check_loop = h.check_loop.clone();
        async move { check_loop.renew_once().await }
    });
    until_set(&entered).await;
    runner.release.set();
    h.check_loop.wait_for("m_1").await;
    settle().await;
    answer.set();
    assert!(!pass.await.unwrap());
    assert_eq!(
        h.repository.with(|state| state.live_reads.clone()),
        vec![vec![token]]
    );
    assert!(logs.starting("monitor_evaluator.lease_lost").is_empty());
    assert!(runner.cancelled().is_empty());
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "cancelled")]
        ),
        0.0
    );
    assert!(h.check_loop.running().is_empty());
}

#[tokio::test]
async fn an_ended_lease_is_neither_renewed_lost_nor_cancelled_at_its_deadline() {
    let runner = Arc::new(IdleRunner::default());
    let (h, _) = one_check(runner.clone(), |state| state.renew_all = true).await;
    h.check_loop
        .lease_of("m_1")
        .unwrap()
        .update(|lease| lease.ended = true);
    let (logs, _guard) = Capture::install();
    h.clock.advance(21.0);
    assert!(!h.check_loop.renew_once().await);
    h.clock.advance(60.0);
    h.check_loop.enforce_deadlines();
    assert!(!h.check_loop.renew_once().await);
    settle().await;
    assert_eq!(
        h.repository
            .with(|state| (state.renewals.len(), state.live_reads.len())),
        (0, 0)
    );
    assert!(logs.starting("monitor_evaluator.lease_lost").is_empty());
    assert!(runner.cancelled().is_empty());
    assert_eq!(h.check_loop.running(), vec!["m_1"]);
    runner.release.set();
    h.check_loop.wait_for("m_1").await;
}

async fn claim_one_each(h: &Harness, contexts: &[&str], gap: f64) {
    for context in contexts {
        h.repository.with(|state| {
            state.rounds.insert(
                context.to_string(),
                [round(vec![claimed(&format!("m_{context}"))], None, t0())].into(),
            );
        });
        h.check_loop.clear_next_rounds();
        h.check_loop.claim_round().await;
        settle().await;
        h.clock.advance(gap);
    }
}

#[tokio::test]
async fn busy_renewals_preserve_the_deadline_and_retry_without_waiting_a_full_period() {
    let _logging = Capture::install();
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["t_c"], runner.clone(), |_| {}).await;
    claim_one_each(&h, &["t_c"], 1.0).await;
    h.repository.with(|state| {
        state.renew_busy = ["t_c".to_string()].into();
        state.renew_all = true;
    });
    let before = |id: &str| h.check_loop.lease_of(id).unwrap().get().deadline;
    let c_before = before("m_t_c");
    h.clock.advance(21.0);
    assert!(h.check_loop.renew_once().await);
    let order: Vec<String> = h.repository.with(|state| {
        state
            .renewals
            .iter()
            .map(|r| r.context_key.clone())
            .collect()
    });
    assert_eq!(order, vec!["t_c"]);
    assert_eq!(before("m_t_c"), c_before);
    let renewals = tokio::spawn(h.check_loop.clone().renewals());
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
    renewals.abort();
    let _ = renewals.await;
    let waits: Vec<f64> = h
        .clock
        .slept()
        .into_iter()
        .filter(|seconds| *seconds > DEADLINE_TICK_SECONDS)
        .collect();
    assert_eq!(waits[..3], [5.0, 0.5, 0.5]);
    runner.release.set();
    h.check_loop.wait_for("m_t_c").await;
}

#[tokio::test]
async fn renewals_cancel_checks_at_their_deadlines_while_a_renewal_is_stuck() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["t_a"], runner.clone(), |_| {}).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "t_a".into(),
            [round(vec![claimed("m_t_a"), claimed("m_t_b")], None, t0())].into(),
        );
    });
    h.check_loop.claim_round().await;
    settle().await;
    let (entered, release) = (Arc::new(Event::new()), Arc::new(Event::new()));
    h.repository.with(|state| {
        state.renew_all = true;
        state.renew_hold = Some(release.clone());
        state.renew_entered = Some(entered.clone());
    });
    let (logs, _guard) = Capture::install();
    let renewals = tokio::spawn(h.check_loop.clone().renewals());
    tokio::task::yield_now().await;
    h.clock.advance(21.0);
    for _ in 0..200 {
        if entered.is_set() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(entered.is_set());
    h.clock.advance(40.0);
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
    assert!(h.repository.with(|state| state.renew_returned.is_empty()));
    let mut cancelled = runner.cancelled();
    cancelled.sort();
    assert_eq!(cancelled, vec!["m_t_a", "m_t_b"]);
    assert_eq!(
        logs.lines()
            .iter()
            .filter(|line| line
                .message
                .contains("its lease ran out before it could be renewed"))
            .count(),
        2
    );
    release.set();
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        h.repository.with(|state| state.renew_returned.clone()),
        vec!["t_a"]
    );
    assert!(h.check_loop.running().is_empty());
    renewals.abort();
    let _ = renewals.await;
}

#[tokio::test]
async fn a_claim_that_counted_more_live_leases_than_the_cap_is_reported() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    let over = ClaimRound {
        live_leases: Some(11),
        ..round(Vec::new(), None, t0())
    };
    let at_cap = ClaimRound {
        live_leases: Some(10),
        ..round(Vec::new(), None, t0())
    };
    h.repository.with(|state| {
        state.rounds.insert("alpha".into(), [over, at_cap].into());
    });
    let (logs, _guard) = Capture::install();
    h.check_loop.claim_round().await;
    h.check_loop.clear_next_rounds();
    h.check_loop.claim_round().await;
    let lines = logs.starting("monitor_evaluator.check_lease_cap_exceeded");
    assert_eq!(
        lines,
        vec!["monitor_evaluator.check_lease_cap_exceeded context=alpha live=11 cap=10: a claim counted more live \
              check leases than the context's cap under its claim lock, and leased nothing"]
    );
    assert_eq!(
        logs.lines()
            .into_iter()
            .find(|line| line
                .message
                .starts_with("monitor_evaluator.check_lease_cap_exceeded"))
            .map(|line| line.level),
        Some(tracing::Level::ERROR)
    );
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_lease_cap_exceeded_total",
            &[("evaluation_context", "alpha")]
        ),
        1.0
    );
}

#[tokio::test(start_paused = true)]
async fn a_claim_answered_after_the_drain_began_hands_its_checks_back_unstarted() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    let hold = Arc::new(Event::new());
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![claimed("m_late")], None, t0())].into(),
        );
        state.claim_hold = Some(hold.clone());
    });
    let round_task = tokio::spawn({
        let check_loop = h.check_loop.clone();
        async move { check_loop.claim_round().await }
    });
    settle().await;
    let (logs, _guard) = Capture::install();
    let drain = tokio::spawn({
        let (check_loop, deadline) = (h.check_loop.clone(), h.clock.monotonic() + 240.0);
        async move { check_loop.drain(deadline).await }
    });
    settle().await;
    assert!(
        !drain.is_finished(),
        "the drain waits for the claim in flight"
    );
    hold.set();
    drain.await.unwrap();
    round_task.await.unwrap();
    assert!(
        runner.started().is_empty(),
        "nothing started after the drain began"
    );
    assert!(h.check_loop.running().is_empty());
    let released: Vec<String> = h.repository.with(|state| {
        state
            .released
            .iter()
            .map(|(_, monitor, _)| monitor.clone())
            .collect()
    });
    assert_eq!(released, vec!["m_late"]);
    assert_eq!(
        logs.starting("monitor_evaluator.claimed_after_stop"),
        vec!["monitor_evaluator.claimed_after_stop context=alpha released=1: a claim sent before shutdown began \
              returned after it; its checks were handed back, not started"]
    );
}

#[tokio::test]
async fn shutdown_stops_claiming_then_cancels_and_only_then_releases_leases() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    *runner.events.lock().unwrap() = Some(h.repository.clone());
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![claimed("m_1")], None, t0())].into(),
        );
    });
    h.check_loop.claim_round().await;
    settle().await;
    let (logs, _guard) = Capture::install();
    h.check_loop.drain(h.clock.monotonic()).await;
    assert_eq!(
        h.repository.with(|state| state.events.clone()),
        vec!["cancelled:m_1", "release:m_1"]
    );
    assert!(h.check_loop.running().is_empty());
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "cancelled")]
        ),
        1.0
    );
    h.check_loop.claim_round().await;
    assert_eq!(claim_count(&h.repository), 1);
    assert_eq!(
        logs.starting("monitor_evaluator.drained_checks"),
        vec!["monitor_evaluator.drained_checks cancelled_and_released=1"]
    );
}

#[tokio::test]
async fn a_check_that_finishes_within_the_drain_is_not_cancelled_or_released() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![claimed("m_1")], None, t0())].into(),
        );
    });
    h.check_loop.claim_round().await;
    settle().await;
    runner.release.set();
    h.check_loop.drain(h.clock.monotonic() + 240.0).await;
    assert!(runner.cancelled().is_empty());
    assert!(h.repository.with(|state| state.released.is_empty()));
}

#[tokio::test(start_paused = true)]
async fn a_check_past_its_cap_is_cancelled_and_counted_and_its_lease_runs_out() {
    let runner = Arc::new(IdleRunner::default());
    let h = harness(&["alpha"], runner.clone(), |_| {}).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![claimed("m_slow")], None, t0())].into(),
        );
    });
    let (logs, _guard) = Capture::install();
    h.check_loop.claim_round().await;
    h.check_loop.wait_for("m_slow").await;
    assert_eq!(runner.cancelled(), vec!["m_slow"]);
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "cancelled")]
        ),
        1.0
    );
    assert_eq!(
        logs.starting("monitor_evaluator.check_over_cap"),
        vec!["monitor_evaluator.check_over_cap context=alpha monitor_id=m_slow cap=120s: cancelled; its lease runs out"]
    );
    assert!(h.repository.with(|state| state.released.is_empty()));
}

#[tokio::test]
async fn a_check_that_fails_is_counted_and_its_place_frees() {
    struct Failing;
    impl CheckRunner for Failing {
        fn run(
            &self,
            _request: CheckRequest,
        ) -> futures::future::BoxFuture<'_, Result<CheckOutcome, crate::check::CheckError>>
        {
            Box::pin(async {
                Err(crate::check::CheckError(
                    "Postgres went away mid-write".into(),
                ))
            })
        }
    }
    let h = harness(&["alpha"], Arc::new(Failing), |_| {}).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![claimed("m_1")], None, t0())].into(),
        );
    });
    let (logs, _guard) = Capture::install();
    h.check_loop.claim_round().await;
    settle().await;
    assert!(h.check_loop.running().is_empty());
    assert_eq!(
        h.metrics
            .total("monitor_evaluator_checks_total", &[("outcome", "failed")]),
        1.0
    );
    let failed = logs
        .lines()
        .into_iter()
        .find(|line| line.message.starts_with("monitor_evaluator.check_failed"))
        .unwrap();
    assert_eq!(failed.message, "monitor_evaluator.check_failed context=alpha monitor_id=m_1 due_at=2026-11-10T22:00:00+00:00");
    assert_eq!(
        failed.fields,
        vec![(
            "exception.message".to_string(),
            "Postgres went away mid-write".to_string()
        )]
    );
}

#[tokio::test]
async fn repeated_rounds_record_heartbeats_at_most_every_five_seconds_until_failure() {
    let _logging = Capture::install();
    let h = harness(&["t_a"], Arc::new(IdleRunner::default()), |_| {}).await;
    h.check_loop.claim_round().await;
    settle().await;
    h.clock.advance(5.0);
    h.check_loop.claim_round().await;
    let order: Vec<String> = h.repository.with(|state| {
        state
            .claims
            .iter()
            .map(|claim| claim.context_key.clone())
            .collect()
    });
    assert_eq!(order, vec!["t_a", "t_a"]);
    settle().await;
    h.clock.advance(1.0);
    h.check_loop.claim_round().await;
    settle().await;
    assert_eq!(h.heartbeats.recorded.lock().unwrap().len(), 2);
    h.repository
        .with(|state| state.claim_error = Some("down".into()));
    h.clock.advance(5.0);
    h.check_loop.claim_round().await;
    settle().await;
    assert_eq!(
        h.heartbeats.recorded.lock().unwrap().last().cloned(),
        Some(("evaluator-a".to_string(), false))
    );
    assert_eq!(
        h.metrics
            .gauges()
            .iter()
            .filter(|(name, _, _)| name == "monitor_evaluator_claim_round_seconds")
            .count(),
        4
    );
}

#[tokio::test]
async fn a_claim_in_a_context_with_no_poll_state_is_made_exactly_as_before() {
    let h = harness(&[CONTEXT], Arc::new(RecordingRunner::default()), |_| {}).await;
    h.check_loop.claim_round().await;
    let claim = h.repository.with(|state| state.claims[0].clone());
    assert_eq!(
        claim,
        ClaimRequest {
            context_key: CONTEXT.into(),
            replica: "evaluator-a".into(),
            free_places: 16,
            running_here: vec![],
            context_cap: 10,
            lease_seconds: 60,
            hold_seconds: 150.0,
            lock_timeout_ms: 2000,
            probe: false,
            polled: None,
        }
    );
    assert_eq!(h.check_loop.refresh.current(), Some(CONTEXT));
    assert!(h.check_loop.refresh.hold(CONTEXT).is_none());
}

#[tokio::test]
async fn an_unknown_refresh_holds_only_until_progress_is_known_for_the_installation() {
    let h = harness(&[CONTEXT], Arc::new(RecordingRunner::default()), |_| {}).await;
    h.check_loop.refresh.record_progress(false);
    h.check_loop.claim_round().await;
    let held = h
        .repository
        .with(|state| state.claims[0].polled.clone())
        .unwrap();
    assert_eq!((held.stored_through, held.read_through), (None, None));
    assert_eq!((held.bound_seconds, held.unread.len()), (12_000.0, 0));
    h.check_loop.refresh.record_progress(true);
    h.clock.advance(5.0);
    h.check_loop.claim_round().await;
    assert!(h.repository.with(|state| state.claims[1].polled.is_none()));
    for _ in 0..32 {
        assert!(h.check_loop.refresh.hold("other").is_some());
        h.check_loop.refresh.refresh();
        h.clock.advance(5.0);
        h.check_loop.claim_round().await;
        assert_eq!(h.check_loop.kept(), [1, 1, 0]);
    }
}

#[tokio::test]
async fn an_overdue_claim_reaches_the_runner_without_a_poll_cursor() {
    let runner = Arc::new(RecordingRunner::default());
    let h = harness(&[CONTEXT], runner.clone(), |_| {}).await;
    let overdue = ClaimedCheck {
        poll_overdue: true,
        cadence_seconds: Some(300),
        ..claimed("m_demo1")
    };
    h.repository.with(|state| {
        state
            .rounds
            .insert(CONTEXT.into(), [round(vec![overdue], None, t0())].into());
    });
    h.check_loop.claim_round().await;
    settle().await;
    let requests = runner.requests();
    assert_eq!(requests[0].poll_error, Some(poll_overdue_error(t0(), None)));
    assert_eq!(requests[0].hold_seconds, Some(150.0));
}

#[tokio::test]
async fn a_point_waiting_for_the_poll_is_data_delayed_and_says_so() {
    let h = harness(&[CONTEXT], Arc::new(RecordingRunner::default()), |_| {}).await;
    h.check_loop.refresh.record_progress(false);
    h.repository.with(|state| {
        let mut held = round(vec![], None, t0());
        held.held = vec![
            HeldPoint {
                monitor_id: "m_polled".into(),
                due_at: add_seconds(t0(), -300.0),
                waits_for_poll: true,
            },
            HeldPoint {
                monitor_id: "m_other".into(),
                due_at: add_seconds(t0(), -60.0),
                waits_for_poll: false,
            },
        ];
        state.rounds.insert(CONTEXT.into(), [held].into());
    });
    let (logs, _guard) = Capture::install();
    h.check_loop.claim_round().await;
    assert_eq!(
        h.metrics
            .total("monitor_evaluator_data_delayed_total", &[("lag", "poll")]),
        1.0
    );
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_data_delayed_total",
            &[("lag", "assumed")]
        ),
        1.0
    );
    let lines = logs.starting("monitor.check_data_delayed");
    assert!(lines[0].ends_with(" lag=poll measured_lag_seconds=none poll_read_through=none"));
    assert!(lines[1].ends_with(" lag=assumed measured_lag_seconds=none"));
}

#[path = "../../../struct-monitors/tests/installed/support/interleave.rs"]
mod interleave;

use struct_monitors::reader::ReadAnswer;
use struct_monitors_test_store::{Cell, MemoryStore, Row, Tables};
use struct_ql::value::{Row as ClickHouseRow, RowValue};

use crate::join::{timestamp, CheckSignals, Joined};
use crate::signals::Signals as ProcessSignals;

struct Telemetry {
    count: std::sync::Mutex<f64>,
    reads: std::sync::atomic::AtomicUsize,
}

impl Default for Telemetry {
    fn default() -> Self {
        Telemetry {
            count: std::sync::Mutex::new(25.0),
            reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl struct_monitors::Reader for Telemetry {
    fn read(
        &self,
        request: &struct_ql::ReadRequest,
        _budget_seconds: f64,
    ) -> impl std::future::Future<Output = ReadAnswer> + Send {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let hangs = format!("{} {:?}", request.sql, request.parameters).contains("svc-query");
        let answer = if request.sql.contains("default.rollup")
            || request.sql.contains("default.ingested_at_cutovers")
        {
            ReadAnswer::Rows(Vec::new())
        } else {
            ReadAnswer::Rows(vec![ClickHouseRow::new(vec![(
                "value".into(),
                RowValue::Float(*self.count.lock().unwrap()),
            )])])
        };
        async move {
            if hangs {
                std::future::pending::<()>().await;
            }
            answer
        }
    }
}

struct InMemoryChecks {
    joined: Joined,
    store: interleave::Interleaved<'static, MemoryStore>,
    reader: Telemetry,
    metrics: Arc<RecordingMetrics>,
    clock: Arc<ManualClock>,
}

impl CheckRunner for InMemoryChecks {
    fn run(
        &self,
        request: CheckRequest,
    ) -> futures::future::BoxFuture<'_, Result<CheckOutcome, crate::check::CheckError>> {
        Box::pin(self.joined.run(&self.store, &self.reader, request))
    }
}

fn parse_trees() -> struct_ql::Trees {
    use struct_ql::parse::{Agg, FilterNode, Value};
    let mut trees = struct_ql::Trees::new();
    trees.insert_aggregation(
        "count()",
        Ok(Agg {
            func: "count".into(),
            arg: None,
            order_by: None,
        }),
    );
    for service in ["svc-write", "svc-query"] {
        trees.insert_filter(
            format!("service.name = '{service}'"),
            Ok(FilterNode::Cmp {
                key: "service.name".into(),
                op: "=".into(),
                value: Value::Str(service.into()),
                negated: false,
            }),
        );
    }
    trees
}

fn leased_monitor(service: &str, claimed: &ClaimedCheck) -> Row {
    let json = |text: &str| Cell::Json(struct_ql::json::Json::parse(text).unwrap());
    let condition = format!(
        r#"{{"condition":{{"version":"struct-condition/1","kind":"monitor","window":"5m","cadence":"5m","queries":[{{"name":"A","signal":"traces","filter":"service.name = '{service}'","aggregation":"count()"}}],"detect":{{"kind":"threshold","on":"A","op":">","value":10}}}},"preset":null}}"#
    );
    let created = Cell::Time(timestamp(add_seconds(t0(), -86_400.0)));
    vec![
        ("id".into(), Cell::Text(claimed.monitor_id.clone())),
        ("name".into(), Cell::Text(claimed.monitor_id.clone())),
        ("severity".into(), Cell::Text("warning".into())),
        ("source_type".into(), Cell::Text("condition".into())),
        ("source_config".into(), json(&condition)),
        ("evaluation_window_seconds".into(), Cell::Int(300)),
        ("cadence_seconds".into(), Cell::Int(300)),
        (
            "threshold".into(),
            json(r#"{"comparator":"gt","value":10}"#),
        ),
        ("for_seconds".into(), Cell::Int(0)),
        ("recovery_for_seconds".into(), Cell::Int(0)),
        ("enabled".into(), Cell::Bool(true)),
        ("silenced_until".into(), Cell::Null),
        ("current_state".into(), Cell::Text("inactive".into())),
        ("next_eval_at".into(), Cell::Time(timestamp(claimed.due_at))),
        ("last_evaluated_at".into(), Cell::Null),
        (
            "evaluation_revision".into(),
            Cell::Uuid("0bd86a2f-3bf4-59e4-af11-2e957b2c1317".into()),
        ),
        ("retry_eval_at".into(), Cell::Null),
        ("failed_checks_in_a_row".into(), Cell::Int(0)),
        ("last_check_error".into(), Cell::Null),
        ("unhealthy_since".into(), Cell::Null),
        ("counted_check_ids".into(), Cell::Null),
        ("lease_owner".into(), Cell::Text("evaluator-a".into())),
        (
            "lease_token".into(),
            Cell::Uuid(claimed.lease_token.to_string()),
        ),
        (
            "lease_until".into(),
            Cell::Time(timestamp(claimed.lease_until)),
        ),
        ("attempts".into(), Cell::Int(i64::from(claimed.attempts))),
        ("claimed_at".into(), Cell::Time(timestamp(t0()))),
        ("labels".into(), json("{}")),
        ("group_by_keys".into(), json("[]")),
        (
            "delivery_configs".into(),
            json(r#"[{"type":"slack","config":{"channel":"C1"}}]"#),
        ),
        ("notification_group_ids".into(), json("[]")),
        ("no_data_behavior".into(), Cell::Text("ignore".into())),
        ("no_data_threshold_seconds".into(), Cell::Int(600)),
        ("group_expiry_seconds".into(), Cell::Int(86_400)),
        ("group_last_seen".into(), Cell::Null),
        ("deleted_at".into(), Cell::Null),
        ("created_at".into(), created.clone()),
        ("updated_at".into(), created),
    ]
}

fn in_memory_checks(
    monitors: &[(&str, &ClaimedCheck)],
    hold: &Arc<Event>,
    change: impl FnOnce(&mut EvaluatorConfig),
) -> Arc<InMemoryChecks> {
    in_memory_checks_with(monitors, hold, change, None, false)
}

fn in_memory_checks_with(
    monitors: &[(&str, &ClaimedCheck)],
    hold: &Arc<Event>,
    change: impl FnOnce(&mut EvaluatorConfig),
    journal: Option<Arc<std::sync::Mutex<Vec<String>>>>,
    paced: bool,
) -> Arc<InMemoryChecks> {
    let mut tables = Tables::default();
    for (service, claimed) in monitors {
        tables
            .rows_mut("monitors")
            .push(leased_monitor(service, claimed));
    }
    let store: &'static MemoryStore =
        Box::leak(Box::new(MemoryStore::new("alpha", tables, timestamp(t0()))));
    let hold = hold.clone();
    let mut store = interleave::Interleaved::new(store)
        .before("finish_check", Box::pin(async move { hold.wait().await }));
    if let Some(journal) = journal {
        store = store.with_journal(journal);
    }
    let mut config = EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST);
    config.words = crate::fakes::WORDS;
    change(&mut config);
    let metrics = Arc::new(RecordingMetrics::default());
    let signals = Arc::new(CheckSignals {
        signals: ProcessSignals::new(Some(metrics.clone()), "evaluator-a")
            .with_words(crate::fakes::WORDS),
    });
    let clock = Arc::new(ManualClock::new(t0()));
    let checks_clock: Arc<dyn Clock> = if paced {
        Arc::new(Paced(clock.clone()))
    } else {
        clock.clone()
    };
    Arc::new(InMemoryChecks {
        joined: Joined::new(
            checks_clock,
            Arc::new(parse_trees()),
            signals,
            &config,
            None,
            "default".into(),
        ),
        store,
        reader: Telemetry::default(),
        metrics,
        clock,
    })
}

fn check_request(checks: &InMemoryChecks, claimed: &ClaimedCheck) -> CheckRequest {
    check_request_and_lease(checks, claimed).0
}

fn check_request_and_lease(
    checks: &InMemoryChecks,
    claimed: &ClaimedCheck,
) -> (CheckRequest, Arc<Lease>) {
    let now = checks.clock.monotonic();
    let lease = Arc::new(Lease::new(LeaseState {
        claimed_mono: now,
        deadline: now + 58.0,
        renewed_mono: now,
        writing: false,
        ended: false,
        lost: false,
        shutting_down: false,
    }));
    let request = CheckRequest {
        context_key: "alpha".into(),
        claimed: claimed.clone(),
        lease: LeaseHandle::new(lease.clone(), checks.clock.clone()),
        hold_seconds: None,
        poll_error: None,
    };
    (request, lease)
}

struct Paced(Arc<ManualClock>);

impl Clock for Paced {
    fn monotonic(&self) -> f64 {
        self.0.monotonic()
    }

    fn now(&self) -> Wall {
        self.0.now()
    }

    fn sleep(&self, value: f64) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(seconds(value)))
    }

    fn wait<'a>(&'a self, event: &'a Event, value: f64) -> futures::future::BoxFuture<'a, bool> {
        self.0.wait(event, value)
    }
}

type Journal = Arc<std::sync::Mutex<Vec<String>>>;

type Received = Arc<std::sync::Mutex<Vec<(String, String, String)>>>;

struct JournaledSender {
    inner: crate::fakes::FakeSender,
    journal: Journal,
    store: &'static MemoryStore,
    received: Received,
    replica: &'static str,
}

impl JournaledSender {
    fn render(&self, delivery_id: &str) {
        use struct_monitors::model::{DELIVERY_ACTION_FIRING, DELIVERY_ACTION_RESOLVED};
        use struct_monitors_test_store::cell;
        let tables = self.store.dump();
        let Some(row) = tables
            .rows("monitor_delivery")
            .iter()
            .find(|row| cell(row, "id").text() == Some(delivery_id))
        else {
            return;
        };
        let text = |column: &str| cell(row, column).text().unwrap_or_default().to_string();
        let (firing, monitor, action) = (text("firing_id"), text("monitor_id"), text("action"));
        let closed = tables.rows("monitor_firings").iter().any(|row| {
            cell(row, "id").text() == Some(firing.as_str()) && !cell(row, "ended_at").is_null()
        });
        let mut received = self.received.lock().unwrap();
        let recovered = received
            .iter()
            .any(|(of, _, message)| *of == firing && message == "recovered breach");
        let message = match action.as_str() {
            DELIVERY_ACTION_FIRING if closed => "recovered breach",
            DELIVERY_ACTION_FIRING => "page",
            DELIVERY_ACTION_RESOLVED if !recovered => "all-clear",
            _ => return,
        };
        received.push((firing, monitor, message.to_string()));
    }

    fn begin(&self, delivery_id: &str, lease_until: Wall) {
        use struct_monitors_test_store::{cell, set};
        self.journal
            .lock()
            .unwrap()
            .push(format!("send:{delivery_id}"));
        self.render(delivery_id);
        self.store.edit(|tables| {
            for row in tables.rows_mut("monitor_delivery") {
                if cell(row, "id").text() == Some(delivery_id) {
                    let attempts = cell(row, "attempts").int().unwrap_or(0) + 1;
                    set(row, "attempts", Cell::Int(attempts));
                    set(row, "lease_owner", Cell::Text(self.replica.into()));
                    set(row, "lease_until", Cell::Time(timestamp(lease_until)));
                }
            }
        });
    }

    fn delivered(&self, delivery_id: &str) {
        use struct_monitors_test_store::{cell, set};
        let now = self.store.db_now().unwrap_or_else(|| timestamp(t0()));
        self.store.edit(|tables| {
            let mut ledger = Vec::new();
            for row in tables.rows_mut("monitor_delivery") {
                if cell(row, "id").text() != Some(delivery_id) {
                    continue;
                }
                set(row, "status", Cell::Text("delivered".into()));
                let bucket = if cell(row, "action").text() == Some("DISPATCH_RESOLVED") {
                    "resolved"
                } else {
                    "firing"
                };
                ledger.push(vec![
                    ("id".into(), Cell::Text(format!("n-{delivery_id}"))),
                    ("monitor_id".into(), cell(row, "monitor_id").clone()),
                    ("firing_id".into(), cell(row, "firing_id").clone()),
                    ("receiver_type".into(), Cell::Text("slack".into())),
                    (
                        "receiver_key".into(),
                        Cell::Text(format!("slack:C1:{bucket}")),
                    ),
                    ("sent_at".into(), Cell::Time(now)),
                ]);
            }
            tables.rows_mut("monitor_notifications").extend(ledger);
        });
    }
}

impl crate::delivery::DeliverySender for JournaledSender {
    fn send(
        &self,
        key: String,
        row: crate::model::ClaimedDelivery,
        lease_until: Wall,
    ) -> futures::future::BoxFuture<
        '_,
        Result<crate::delivery::SendOutcome, crate::delivery::SendError>,
    > {
        self.begin(&row.id, lease_until);
        let id = row.id.clone();
        let sent = self.inner.send(key, row, lease_until);
        Box::pin(async move {
            let outcome = sent.await;
            assert!(
                matches!(outcome, Ok(crate::delivery::SendOutcome::Delivered)),
                "JournaledSender mirrors only delivered sends in the store, not {outcome:?}: mirror the \
                 delivery loop's handling of that answer before using it"
            );
            self.delivered(&id);
            outcome
        })
    }

    fn annotate(
        &self,
        note: crate::delivery::DeliveryNote,
    ) -> futures::future::BoxFuture<'_, Result<crate::delivery::Annotated, String>> {
        self.inner.annotate(note)
    }
}

fn next_claim(checks: &InMemoryChecks, monitor: &ClaimedCheck, count: f64) -> ClaimedCheck {
    use struct_monitors_test_store::{cell, set};
    *checks.reader.count.lock().unwrap() = count;
    let token = uuid::Uuid::new_v4();
    let lease_until = add_seconds(t0(), 60.0);
    let mut due = None;
    checks.store.inner.edit(|tables| {
        for row in tables.rows_mut("monitors") {
            if cell(row, "id").text() == Some(monitor.monitor_id.as_str()) {
                due = cell(row, "next_eval_at").time();
                set(row, "lease_owner", Cell::Text("evaluator-a".into()));
                set(row, "lease_token", Cell::Uuid(token.to_string()));
                set(row, "lease_until", Cell::Time(timestamp(lease_until)));
            }
        }
    });
    ClaimedCheck {
        due_at: due
            .and_then(crate::join::wall)
            .expect("its last check wrote it back"),
        lease_token: token,
        lease_until,
        ..monitor.clone()
    }
}

struct Deliveries {
    deliveries: Arc<crate::delivery_loop::DeliveryLoop>,
    repository: Arc<FakeRepository>,
    received: Received,
    refresh: Arc<crate::installation::Refresh>,
}

fn deliveries_over(
    checks: &InMemoryChecks,
    journal: &Journal,
    answer: Option<Arc<Event>>,
) -> Deliveries {
    let clock: Arc<dyn Clock> = checks.clock.clone();
    let repository = Arc::new(FakeRepository::with_clock(clock.clone()));
    let refresh = crate::fakes::ready("alpha", clock.clone());
    let sender = crate::fakes::FakeSender::default();
    *sender.hold.lock().unwrap() = answer;
    let store = checks.store.inner;
    let received: Received = Arc::default();
    let deliveries = crate::delivery_loop::DeliveryLoop::for_owner(
        repository.clone(),
        Arc::new(JournaledSender {
            inner: sender,
            journal: journal.clone(),
            store,
            received: received.clone(),
            replica: "evaluator-a",
        }),
        refresh.clone(),
        Arc::new(EvaluatorConfig {
            words: crate::fakes::WORDS,
            ..EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST)
        }),
        clock.clone(),
        ProcessSignals::new(None, "evaluator-a"),
    );
    deliveries.mark_polled("alpha");
    checks.joined.set_hand_over(Arc::new({
        let (repository, deliveries) = (repository.clone(), deliveries.clone());
        move |key: &str, ids: &[String]| {
            use struct_monitors_test_store::cell;
            let now = clock.now();
            let tables = store.dump();
            let written = |id: &str, column: &str| {
                tables
                    .rows("monitor_delivery")
                    .iter()
                    .find(|row| cell(row, "id").text() == Some(id))
                    .and_then(|row| cell(row, column).text())
                    .unwrap_or_default()
                    .to_string()
            };
            repository.with(|state| {
                state
                    .delivery_rows
                    .extend(ids.iter().map(|id| crate::model::ClaimedDelivery {
                        id: id.clone(),
                        monitor_id: written(id, "monitor_id"),
                        firing_id: written(id, "firing_id"),
                        action: written(id, "action"),
                        attempts: 0,
                        lease_token: uuid::Uuid::new_v4(),
                        lease_until: add_seconds(now, 60.0),
                        created_at: now,
                        uncertain: false,
                    }))
            });
            deliveries.hand_over(key, ids);
        }
    }));
    checks.joined.set_still_awaited(Arc::new({
        let deliveries = deliveries.clone();
        move |ids: &[String]| deliveries.awaits_any(ids)
    }));
    checks.joined.set_delivering(Arc::new({
        let deliveries = deliveries.clone();
        move |key: &str| deliveries.delivering(key)
    }));
    Deliveries {
        deliveries,
        repository,
        received,
        refresh,
    }
}

fn messages_of(received: &Received, monitor_id: &str) -> Vec<String> {
    received
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, of, _)| of == monitor_id)
        .map(|(_, _, message)| message.clone())
        .collect()
}

fn written_by(checks: &InMemoryChecks, monitor_id: &str) -> Vec<String> {
    use struct_monitors_test_store::cell;
    checks
        .store
        .inner
        .dump()
        .rows("monitor_delivery")
        .iter()
        .filter(|row| cell(row, "monitor_id").text() == Some(monitor_id))
        .map(|row| cell(row, "action").text().unwrap_or_default().to_string())
        .collect()
}

fn firing_of(checks: &InMemoryChecks, monitor_id: &str) -> String {
    use struct_monitors_test_store::cell;
    checks
        .store
        .inner
        .dump()
        .rows("monitor_firings")
        .iter()
        .find(|row| cell(row, "monitor_id").text() == Some(monitor_id))
        .and_then(|row| cell(row, "id").text())
        .unwrap_or_default()
        .to_string()
}

async fn pass(clock: &ManualClock, seconds: f64) {
    clock.advance(seconds);
    tokio::time::advance(std::time::Duration::from_secs_f64(seconds)).await;
    settle().await;
}

fn unsent_line(monitor_id: &str, firing: &str, page: &str, held_by: &str) -> String {
    format!(
        "monitor_evaluator.handed_sends_unsent context=alpha monitor_id={monitor_id} firing={firing} \
         page={page} held_by={held_by} waited=38.0s: at the check's bound the firing's page was still \
         unattempted or being sent, or could not be read; the check commits its recovery anyway, so the \
         page and its all-clear may reach a receiver as one recovered breach"
    )
}

struct BusyDeliveries {
    checks: Arc<InMemoryChecks>,
    monitors: Vec<ClaimedCheck>,
    deliveries: Arc<crate::delivery_loop::DeliveryLoop>,
    repository: Arc<FakeRepository>,
    pages: Vec<String>,
    answer: Arc<Event>,
    journal: Journal,
    received: Received,
    refresh: Arc<crate::installation::Refresh>,
}

impl BusyDeliveries {
    fn messages(&self, monitor: &ClaimedCheck) -> Vec<String> {
        messages_of(&self.received, &monitor.monitor_id)
    }

    fn next_claim(&self, monitor: &ClaimedCheck, count: f64) -> ClaimedCheck {
        next_claim(&self.checks, monitor, count)
    }
}

async fn six_pages_for_four_places() -> BusyDeliveries {
    let journal: Journal = Arc::default();
    let monitors: Vec<ClaimedCheck> = (1..=6).map(|n| claimed(&format!("m_{n}"))).collect();
    let listed: Vec<(&str, &ClaimedCheck)> = monitors
        .iter()
        .map(|monitor| ("svc-write", monitor))
        .collect();
    let hold = Arc::new(Event::new());
    hold.set();
    let checks = in_memory_checks_with(&listed, &hold, |_| {}, Some(journal.clone()), true);
    let answer = Arc::new(Event::new());
    let Deliveries {
        deliveries,
        repository,
        received,
        refresh,
    } = deliveries_over(&checks, &journal, Some(answer.clone()));
    let mut pages = Vec::new();
    for monitor in &monitors {
        let outcome = checks.run(check_request(&checks, monitor)).await.unwrap();
        assert_eq!(
            outcome.delivery_ids.len(),
            1,
            "{} paged",
            monitor.monitor_id
        );
        pages.extend(outcome.delivery_ids);
    }
    deliveries.take_handed().await;
    settle().await;
    assert_eq!(sends(&journal), pages[..4].to_vec());
    assert_eq!(deliveries.free_places(), 0);
    assert_eq!(
        received.lock().unwrap().len(),
        4,
        "the first four pages are in flight"
    );
    BusyDeliveries {
        checks,
        monitors,
        deliveries,
        repository,
        pages,
        answer,
        journal,
        received,
        refresh,
    }
}

fn sends(journal: &Journal) -> Vec<String> {
    journal
        .lock()
        .unwrap()
        .iter()
        .filter_map(|entry| entry.strip_prefix("send:").map(str::to_string))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn with_every_delivery_place_taken_a_recovery_commits_only_after_its_queued_page_is_sent() {
    let _logging = Capture::install();
    let busy = six_pages_for_four_places().await;
    let next = busy.next_claim(&busy.monitors[4], 0.0);
    let before = busy.journal.lock().unwrap().len();
    let run = tokio::spawn({
        let (checks, request) = (busy.checks.clone(), check_request(&busy.checks, &next));
        async move {
            let started = tokio::time::Instant::now();
            checks.run(request).await.unwrap();
            started.elapsed().as_secs_f64()
        }
    });
    settle().await;
    assert!(!run.is_finished(), "waits for m_5's page");
    assert_eq!(
        busy.checks.joined.write_slots().free(),
        3,
        "outside its write phase"
    );
    assert_eq!(written_by(&busy.checks, "m_5"), vec!["DISPATCH_FIRING"]);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    busy.answer.set();
    settle().await;
    busy.deliveries.take_handed().await;
    let waited = run.await.unwrap();
    let journal = busy.journal.lock().unwrap()[before..].to_vec();
    let at = |entry: &str| journal.iter().position(|e| e == entry);
    let (first_read, sent, closed) = (
        at("page_pending").expect("the page was read"),
        at(&format!("send:{}", busy.pages[4])).expect("the page was sent"),
        at("close_firing_with_monitor_state").expect("the firing was closed"),
    );
    assert!(
        first_read < sent && sent < closed,
        "read, then sent, then closed: {journal:?}"
    );
    assert!((0.5..=0.76).contains(&waited), "waited {waited} s");
    assert_eq!(sends(&busy.journal), busy.pages);
    assert_eq!(
        written_by(&busy.checks, "m_5"),
        vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]
    );
}

#[tokio::test(start_paused = true)]
async fn with_every_delivery_place_busy_past_2_s_a_catch_up_sends_its_page_then_its_all_clear() {
    let _logging = Capture::install();
    let busy = six_pages_for_four_places().await;
    let monitor = &busy.monitors[4];
    let next = busy.next_claim(monitor, 0.0);
    let run = tokio::spawn({
        let (checks, request) = (busy.checks.clone(), check_request(&busy.checks, &next));
        async move {
            let started = tokio::time::Instant::now();
            let outcome = checks.run(request).await;
            (started.elapsed().as_secs_f64(), outcome)
        }
    });
    settle().await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    busy.answer.set();
    settle().await;
    busy.deliveries.take_handed().await;
    settle().await;
    let (waited, outcome) = run.await.unwrap();
    let outcome = outcome.unwrap();
    busy.deliveries.take_handed().await;
    settle().await;
    assert_eq!(
        busy.messages(monitor),
        vec!["page", "all-clear"],
        "what m_5's receiver got"
    );
    assert_eq!(
        (outcome.outcome.as_str(), outcome.delivery_ids.len()),
        ("completed", 1)
    );
    assert!((3.0..=3.26).contains(&waited), "waited {waited} s");
}

#[tokio::test(start_paused = true)]
async fn with_no_delivery_place_freeing_a_recovery_waits_until_its_lease_bound_and_finishes_inside_its_lease(
) {
    let (logs, _capture) = Capture::install();
    let busy = six_pages_for_four_places().await;
    let monitor = &busy.monitors[4];
    let next = busy.next_claim(monitor, 0.0);
    let request = check_request(&busy.checks, &next);
    let lease = request.lease.clone();
    let claimed_at = busy.checks.clock.monotonic();
    assert_eq!(lease.deadline() - claimed_at, 58.0);
    let run = tokio::spawn({
        let checks = busy.checks.clone();
        async move {
            let started = tokio::time::Instant::now();
            let outcome = checks.run(request).await;
            (started.elapsed().as_secs_f64(), outcome)
        }
    });
    settle().await;
    pass(&busy.checks.clock, 37.5).await;
    assert!(!run.is_finished(), "still waiting 37.5 s after its claim");
    pass(&busy.checks.clock, 0.5).await;
    let (waited, outcome) = run.await.unwrap();
    assert!((38.0..38.01).contains(&waited), "waited {waited} s");
    assert_eq!(
        outcome.unwrap().outcome,
        "completed",
        "its write-back went through"
    );
    assert!(lease.alive(), "inside its lease");
    assert_eq!(lease.deadline() - busy.checks.clock.monotonic(), 20.0);
    assert_eq!(
        logs.starting("monitor_evaluator.handed_sends_unsent"),
        vec![unsent_line(
            "m_5",
            &firing_of(&busy.checks, "m_5"),
            &busy.pages[4],
            "this_replica"
        )]
    );
    assert_eq!(sends(&busy.journal), busy.pages[..4].to_vec(), "never sent");
    busy.answer.set();
    settle().await;
    busy.deliveries.take_handed().await;
    settle().await;
    assert_eq!(busy.messages(monitor), vec!["recovered breach"]);
}

#[tokio::test(start_paused = true)]
async fn a_check_that_closes_nothing_reads_no_page_and_never_waits() {
    let busy = six_pages_for_four_places().await;
    let next = busy.next_claim(&busy.monitors[4], 25.0);
    let before = busy.journal.lock().unwrap().len();
    let started = tokio::time::Instant::now();
    let outcome = busy
        .checks
        .run(check_request(&busy.checks, &next))
        .await
        .unwrap();
    assert_eq!(started.elapsed(), std::time::Duration::ZERO);
    assert_eq!(outcome.outcome, "completed");
    let journal = busy.journal.lock().unwrap()[before..].to_vec();
    assert!(!journal.iter().any(|e| e == "page_pending"), "{journal:?}");
    assert_eq!(
        sends(&busy.journal),
        busy.pages[..4].to_vec(),
        "still queued"
    );
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_ends_a_recoverys_wait_for_its_page_at_once() {
    let (logs, _capture) = Capture::install();
    let busy = six_pages_for_four_places().await;
    let next = busy.next_claim(&busy.monitors[4], 0.0);
    let run = tokio::spawn({
        let (checks, request) = (busy.checks.clone(), check_request(&busy.checks, &next));
        async move {
            let started = tokio::time::Instant::now();
            let outcome = checks.run(request).await;
            (started.elapsed().as_secs_f64(), outcome)
        }
    });
    settle().await;
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    assert!(!run.is_finished(), "waits for m_5's queued page");
    busy.deliveries.stop_claiming();
    let (waited, outcome) = run.await.unwrap();
    assert_eq!(outcome.unwrap().outcome, "completed");
    assert!((5.0..=5.26).contains(&waited), "waited {waited} s");
    assert_eq!(
        written_by(&busy.checks, "m_5"),
        vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]
    );
    assert!(logs
        .starting("monitor_evaluator.handed_sends_unsent")
        .is_empty());
}

#[tokio::test(start_paused = true)]
async fn draining_ends_the_wait_and_a_lost_lease_refuses_the_close() {
    let (logs, _capture) = Capture::install();
    let busy = six_pages_for_four_places().await;
    let next = busy.next_claim(&busy.monitors[4], 0.0);
    let run = tokio::spawn({
        let (checks, request) = (busy.checks.clone(), check_request(&busy.checks, &next));
        async move {
            let started = tokio::time::Instant::now();
            let outcome = checks.run(request).await;
            (started.elapsed().as_secs_f64(), outcome)
        }
    });
    settle().await;
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    assert!(!run.is_finished(), "waits for m_5's queued page");
    busy.checks.store.inner.edit(|tables| {
        for row in tables.rows_mut("monitors") {
            if struct_monitors_test_store::cell(row, "id").text() == Some("m_5") {
                struct_monitors_test_store::set(
                    row,
                    "lease_token",
                    Cell::Uuid(uuid::Uuid::new_v4().to_string()),
                );
            }
        }
    });
    busy.deliveries.stop_claiming();
    let (waited, outcome) = run.await.unwrap();
    let outcome = outcome.unwrap();
    assert_eq!(
        (outcome.outcome.as_str(), outcome.refusal.as_deref()),
        ("refused", Some("lease_lost"))
    );
    assert!((5.0..=5.26).contains(&waited), "waited {waited} s");
    assert_eq!(written_by(&busy.checks, "m_5"), vec!["DISPATCH_FIRING"]);
    assert!(logs
        .starting("monitor_evaluator.handed_sends_unsent")
        .is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_in_flight_page_is_waited_for_until_that_attempt_ends() {
    let (logs, _capture) = Capture::install();
    let busy = six_pages_for_four_places().await;
    let next = busy.next_claim(&busy.monitors[0], 0.0);
    let run = tokio::spawn({
        let (checks, request) = (busy.checks.clone(), check_request(&busy.checks, &next));
        async move {
            let started = tokio::time::Instant::now();
            let outcome = checks.run(request).await;
            (started.elapsed().as_secs_f64(), outcome)
        }
    });
    settle().await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(!run.is_finished(), "m_1's send still holds its page");
    busy.answer.set();
    let (waited, outcome) = run.await.unwrap();
    assert_eq!(outcome.unwrap().outcome, "completed");
    assert!((3.0..=3.26).contains(&waited), "waited {waited} s");
    assert_eq!(
        written_by(&busy.checks, "m_1"),
        vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]
    );
    assert_eq!(messages_of(&busy.received, "m_1"), vec!["page"]);
    assert!(logs
        .starting("monitor_evaluator.handed_sends_unsent")
        .is_empty());
}

struct OtherReplicasPage {
    checks: Arc<InMemoryChecks>,
    deliveries: Arc<crate::delivery_loop::DeliveryLoop>,
    monitor: ClaimedCheck,
    page: String,
    journal: Journal,
    received: Received,
    other: JournaledSender,
}

async fn page_on_another_replica() -> OtherReplicasPage {
    let journal: Journal = Arc::default();
    let monitor = claimed("m_b");
    let hold = Arc::new(Event::new());
    hold.set();
    let checks = in_memory_checks_with(
        &[("svc-write", &monitor)],
        &hold,
        |_| {},
        Some(journal.clone()),
        true,
    );
    let first = checks.run(check_request(&checks, &monitor)).await.unwrap();
    assert_eq!(first.delivery_ids.len(), 1, "m_b paged");
    let Deliveries {
        deliveries,
        received,
        ..
    } = deliveries_over(&checks, &journal, None);
    let other = JournaledSender {
        inner: crate::fakes::FakeSender::default(),
        journal: journal.clone(),
        store: checks.store.inner,
        received: received.clone(),
        replica: "evaluator-b",
    };
    OtherReplicasPage {
        checks,
        deliveries,
        monitor,
        page: first.delivery_ids[0].clone(),
        journal,
        received,
        other,
    }
}

type Running = tokio::task::JoinHandle<(f64, Result<CheckOutcome, crate::check::CheckError>)>;

impl OtherReplicasPage {
    fn next_check(&self) -> (LeaseHandle, Running) {
        let next = next_claim(&self.checks, &self.monitor, 0.0);
        let request = check_request(&self.checks, &next);
        let lease = request.lease.clone();
        let checks = self.checks.clone();
        let run = tokio::spawn(async move {
            let started = tokio::time::Instant::now();
            let outcome = checks.run(request).await;
            (started.elapsed().as_secs_f64(), outcome)
        });
        (lease, run)
    }
}

#[tokio::test(start_paused = true)]
async fn a_recovery_waits_for_its_page_on_another_replica_and_commits_after_that_send() {
    let (logs, _capture) = Capture::install();
    let other = page_on_another_replica().await;
    let before = other.journal.lock().unwrap().len();
    let (_lease, run) = other.next_check();
    settle().await;
    assert!(
        !run.is_finished(),
        "waits for the page the other replica holds"
    );
    assert_eq!(written_by(&other.checks, "m_b"), vec!["DISPATCH_FIRING"]);
    tokio::time::sleep(std::time::Duration::from_millis(4980)).await;
    other.other.begin(&other.page, add_seconds(t0(), 60.0));
    settle().await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!run.is_finished(), "its attempt hasn't ended");
    other.other.delivered(&other.page);
    let (waited, outcome) = run.await.unwrap();
    assert_eq!(outcome.unwrap().outcome, "completed");
    assert!((5.98..=6.24).contains(&waited), "waited {waited} s");
    let journal = other.journal.lock().unwrap()[before..].to_vec();
    let sent = journal
        .iter()
        .position(|e| *e == format!("send:{}", other.page));
    let closed = journal
        .iter()
        .position(|e| e == "close_firing_with_monitor_state");
    assert!(
        matches!((sent, closed), (Some(sent), Some(closed)) if sent < closed),
        "{journal:?}"
    );
    other.deliveries.take_handed().await;
    settle().await;
    assert_eq!(
        messages_of(&other.received, "m_b"),
        vec!["page", "all-clear"]
    );
    assert!(logs
        .starting("monitor_evaluator.handed_sends_unsent")
        .is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_recovery_whose_page_another_replica_never_sends_commits_at_its_bound_and_says_so_once() {
    let (logs, _capture) = Capture::install();
    let other = page_on_another_replica().await;
    let (lease, run) = other.next_check();
    settle().await;
    pass(&other.checks.clock, 37.5).await;
    assert!(!run.is_finished(), "still waiting 37.5 s after its claim");
    pass(&other.checks.clock, 0.5).await;
    let (waited, outcome) = run.await.unwrap();
    assert!((38.0..38.01).contains(&waited), "waited {waited} s");
    assert_eq!(outcome.unwrap().outcome, "completed");
    assert!(lease.alive(), "inside its lease");
    assert_eq!(lease.deadline() - other.checks.clock.monotonic(), 20.0);
    assert_eq!(
        logs.starting("monitor_evaluator.handed_sends_unsent"),
        vec![unsent_line(
            "m_b",
            &firing_of(&other.checks, "m_b"),
            &other.page,
            "another_replica_or_poll"
        )]
    );
    assert_eq!(
        written_by(&other.checks, "m_b"),
        vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]
    );
    other.other.begin(&other.page, add_seconds(t0(), 60.0));
    assert_eq!(
        messages_of(&other.received, "m_b"),
        vec!["recovered breach"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_recovery_whose_page_was_being_sent_by_a_replica_that_stopped_commits_when_that_lease_runs_out(
) {
    let (logs, _capture) = Capture::install();
    let other = page_on_another_replica().await;
    other.other.begin(&other.page, add_seconds(t0(), 10.0));
    let (_lease, run) = other.next_check();
    settle().await;
    pass(&other.checks.clock, 9.5).await;
    assert!(!run.is_finished(), "its lease still runs");
    other
        .checks
        .store
        .inner
        .set_db_now(timestamp(add_seconds(t0(), 10.001)));
    pass(&other.checks.clock, 0.5).await;
    let (waited, outcome) = run.await.unwrap();
    assert_eq!(outcome.unwrap().outcome, "completed");
    assert!((10.0..=10.26).contains(&waited), "waited {waited} s");
    assert!(logs
        .starting("monitor_evaluator.handed_sends_unsent")
        .is_empty());
    assert_eq!(
        written_by(&other.checks, "m_b"),
        vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]
    );
}

async fn check_loop_over(busy: &BusyDeliveries) -> (Arc<CheckLoop>, Arc<RecordingMetrics>) {
    let clock: Arc<dyn Clock> = busy.checks.clock.clone();
    let refresh = busy.refresh.clone();
    let metrics = Arc::new(RecordingMetrics::default());
    let check_loop = CheckLoop::for_owner(
        busy.repository.clone(),
        busy.checks.clone(),
        refresh.clone(),
        Arc::new(FakeWatermark::new(clock.clone(), 120.0)),
        Arc::new(EvaluatorConfig {
            words: crate::fakes::WORDS,
            ..EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST)
        }),
        clock,
        Signals::new(Some(metrics.clone()), "evaluator-a").with_words(crate::fakes::WORDS),
        refresh,
        None,
    )
    .with_rng(Arc::new(FixedRandom(0.5)));
    (check_loop, metrics)
}

struct WaitingCheck {
    busy: BusyDeliveries,
    check_loop: Arc<CheckLoop>,
    metrics: Arc<RecordingMetrics>,
    next: ClaimedCheck,
    lease: Arc<Lease>,
    claimed_at: f64,
}

async fn waiting_check(monitor: usize, change: impl FnOnce(&mut FakeState)) -> WaitingCheck {
    let busy = six_pages_for_four_places().await;
    let (check_loop, metrics) = check_loop_over(&busy).await;
    let next = busy.next_claim(&busy.monitors[monitor], 0.0);
    busy.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![next.clone()], None, t0())].into(),
        );
        change(state);
    });
    let claimed_at = busy.checks.clock.monotonic();
    check_loop.claim_round().await;
    settle().await;
    let lease = check_loop
        .lease_of(&next.monitor_id)
        .expect("the loop runs its check");
    assert_eq!(lease.get().deadline - claimed_at, 58.0);
    assert_eq!(
        check_loop.running(),
        vec![next.monitor_id.clone()],
        "it waits"
    );
    let waiting = WaitingCheck {
        busy,
        check_loop,
        metrics,
        next,
        lease,
        claimed_at,
    };
    waiting.waits_outside_its_write_phase();
    waiting
}

impl WaitingCheck {
    async fn pass(&self, seconds: f64) {
        pass(&self.busy.checks.clock, seconds).await;
    }

    fn waits_outside_its_write_phase(&self) {
        let journal = self.busy.journal.lock().unwrap().clone();
        assert!(journal.iter().any(|e| e == "page_pending"));
        assert_eq!(self.busy.checks.joined.write_slots().free(), 3);
        assert!(!self.lease.get().writing);
        assert_eq!(self.written(), vec!["DISPATCH_FIRING"]);
    }

    fn calls(&self) -> usize {
        self.busy
            .journal
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| !entry.starts_with("send:"))
            .count()
    }

    fn sends_untouched(&self) {
        let mut in_flight = self.busy.pages[..4].to_vec();
        in_flight.sort();
        assert_eq!(sends(&self.busy.journal), self.busy.pages[..4].to_vec());
        assert_eq!(self.busy.deliveries.running(), in_flight);
        assert!(self
            .busy
            .repository
            .with(|state| state.released_deliveries.is_empty()));
    }

    fn written(&self) -> Vec<String> {
        written_by(&self.busy.checks, &self.next.monitor_id)
    }

    fn fell_back(&self, logs: &Capture) -> Vec<String> {
        logs.starting("monitor_evaluator.handed_sends_unsent")
    }

    fn unsent_line(&self, page: usize) -> String {
        unsent_line(
            &self.next.monitor_id,
            &firing_of(&self.busy.checks, &self.next.monitor_id),
            &self.busy.pages[page],
            "this_replica",
        )
    }
}

#[tokio::test(start_paused = true)]
async fn through_the_check_loop_a_waiting_check_is_renewed_and_falls_back_once_at_its_bound() {
    let (logs, _capture) = Capture::install();
    let w = waiting_check(4, |state| state.renew_all = true).await;
    w.pass(21.0).await;
    assert!(!w.check_loop.renew_once().await);
    let renewed: Vec<Vec<uuid::Uuid>> = w.busy.repository.with(|state| {
        state
            .renewals
            .iter()
            .map(|renewal| renewal.tokens.clone())
            .collect()
    });
    assert_eq!(renewed, vec![vec![w.next.lease_token]]);
    assert_eq!(
        w.lease.get().deadline - w.claimed_at,
        21.0 + 58.0,
        "renewed while it waits"
    );
    w.pass(16.5).await;
    w.check_loop.enforce_deadlines();
    assert_eq!(w.check_loop.running(), vec!["m_5"], "37.5 s: still waiting");
    assert!(w.fell_back(&logs).is_empty());
    w.waits_outside_its_write_phase();
    w.pass(0.5).await;
    w.check_loop.wait_for("m_5").await;
    assert_eq!(w.fell_back(&logs), vec![w.unsent_line(4)]);
    let lease = w.lease.get();
    assert!(
        !lease.lost && lease.deadline - w.busy.checks.clock.monotonic() == 41.0,
        "completed inside its renewed lease: {lease:?}"
    );
    assert_eq!(w.written(), vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]);
    assert!(logs.starting("monitor_evaluator.lease_lost").is_empty());
    assert_eq!(
        w.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "cancelled")]
        ),
        0.0
    );
    w.sends_untouched();
}

#[tokio::test(start_paused = true)]
async fn through_the_check_loop_a_waiting_check_whose_renewals_fail_completes_inside_its_first_lease(
) {
    let (logs, _capture) = Capture::install();
    let w = waiting_check(4, |state| {
        state.renew_error = Some(RepoError::Failed("Postgres is away".into()))
    })
    .await;
    w.pass(21.0).await;
    assert!(!w.check_loop.renew_once().await);
    assert_eq!(logs.starting("monitor_evaluator.renew_failed").len(), 1);
    assert_eq!(w.lease.get().deadline - w.claimed_at, 58.0, "not renewed");
    w.pass(16.5).await;
    w.check_loop.enforce_deadlines();
    assert_eq!(w.check_loop.running(), vec!["m_5"], "37.5 s: still waiting");
    w.pass(0.5).await;
    w.check_loop.wait_for("m_5").await;
    assert_eq!(w.fell_back(&logs), vec![w.unsent_line(4)]);
    let lease = w.lease.get();
    assert!(
        !lease.lost && lease.deadline - w.busy.checks.clock.monotonic() == 20.0,
        "completed with 20 s of its first lease left: {lease:?}"
    );
    assert_eq!(w.written(), vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]);
    assert!(logs.starting("monitor_evaluator.lease_lost").is_empty());
    w.sends_untouched();
}

#[tokio::test(start_paused = true)]
async fn through_the_check_loop_a_check_whose_page_is_being_sent_waits_for_that_send_until_its_bound(
) {
    let (logs, _capture) = Capture::install();
    let w = waiting_check(0, |state| state.renew_all = true).await;
    assert!(w.busy.deliveries.running().contains(&w.busy.pages[0]));
    w.pass(21.0).await;
    w.check_loop.renew_once().await;
    w.pass(16.5).await;
    w.check_loop.enforce_deadlines();
    assert_eq!(w.check_loop.running(), vec!["m_1"], "37.5 s: still waiting");
    w.pass(0.5).await;
    w.check_loop.wait_for("m_1").await;
    assert_eq!(w.fell_back(&logs), vec![w.unsent_line(0)]);
    assert!(!w.lease.get().lost);
    assert_eq!(w.written(), vec!["DISPATCH_FIRING", "DISPATCH_RESOLVED"]);
    w.sends_untouched();
}

#[tokio::test(start_paused = true)]
async fn through_the_check_loop_a_check_whose_lease_is_lost_while_it_waits_is_cancelled_and_does_nothing_more(
) {
    let (logs, _capture) = Capture::install();
    let w = waiting_check(4, |_| {}).await;
    w.pass(21.0).await;
    w.check_loop.renew_once().await;
    settle().await;
    assert_eq!(
        logs.starting("monitor_evaluator.lease_lost"),
        vec!["monitor_evaluator.lease_lost context=alpha monitor_id=m_5: the renewal found the lease gone; \
              cancelling the check"]
    );
    w.check_loop.wait_for("m_5").await;
    assert!(w.check_loop.running().is_empty());
    assert_eq!(
        w.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "cancelled")]
        ),
        1.0
    );
    let calls = w.calls();
    w.pass(60.0).await;
    assert_eq!(w.calls(), calls, "no read or write once cancelled");
    assert!(w.fell_back(&logs).is_empty());
    assert_eq!(w.written(), vec!["DISPATCH_FIRING"]);
    w.sends_untouched();
}

#[tokio::test]
async fn a_check_writing_past_its_local_deadline_is_not_cancelled_and_its_lease_keeps_renewing() {
    let hold = Arc::new(Event::new());
    let (write, query) = (claimed("m_write"), claimed("m_query"));
    let checks = in_memory_checks(
        &[("svc-write", &write), ("svc-query", &query)],
        &hold,
        |_| {},
    );
    let h = harness(&["alpha"], checks.clone(), |_| {}).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![write.clone(), query.clone()], None, t0())].into(),
        );
        state.renew_all = true;
    });
    h.check_loop.claim_round().await;
    settle().await;
    let (logs, _guard) = Capture::install();
    h.clock.advance(70.0);
    h.check_loop.enforce_deadlines();
    settle().await;
    assert_eq!(h.check_loop.running(), vec!["m_write"]);
    let lease = h.check_loop.lease_of("m_write").unwrap().get();
    assert_eq!((lease.writing, lease.lost), (true, false));
    assert_eq!(checks.joined.write_slots().free(), 2);
    assert_eq!(
        logs.starting("monitor_evaluator.lease_lost"),
        vec!["monitor_evaluator.lease_lost context=alpha monitor_id=m_query: its lease ran out before it could be \
              renewed; cancelling the check"]
    );
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "cancelled")]
        ),
        1.0
    );
    h.check_loop.renew_once().await;
    assert_eq!(
        h.repository.with(|state| state
            .renewals
            .iter()
            .map(|renewal| renewal.tokens.clone())
            .collect::<Vec<_>>()),
        vec![vec![write.lease_token]]
    );
    let lease = h.check_loop.lease_of("m_write").unwrap().get();
    assert_eq!(
        (lease.lost, lease.deadline),
        (false, h.clock.monotonic() + 58.0)
    );
    hold.set();
    h.check_loop.wait_for("m_write").await;
    assert_eq!(
        checks.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "completed")]
        ),
        1.0
    );
    assert_eq!(checks.joined.write_slots().free(), 3);
}

#[tokio::test]
async fn a_check_waiting_for_a_write_slot_is_not_writing_and_is_cancelled_at_its_deadline() {
    let _logging = Capture::install();
    let hold = Arc::new(Event::new());
    let (first, second) = (claimed("m_first"), claimed("m_second"));
    let checks = in_memory_checks(
        &[("svc-write", &first), ("svc-write", &second)],
        &hold,
        |config| config.write_back_limit = 1,
    );
    let h = harness(&["alpha"], checks.clone(), |_| {}).await;
    h.repository.with(|state| {
        state.rounds.insert(
            "alpha".into(),
            [round(vec![first.clone(), second.clone()], None, t0())].into(),
        );
    });
    h.check_loop.claim_round().await;
    settle().await;
    let writing: Vec<bool> = ["m_first", "m_second"]
        .iter()
        .map(|id| h.check_loop.lease_of(id).unwrap().get().writing)
        .collect();
    let (writer, waiter) = match writing.as_slice() {
        [true, false] => ("m_first", "m_second"),
        [false, true] => ("m_second", "m_first"),
        other => panic!("one check writes and one waits, not {other:?}"),
    };
    assert_eq!(checks.joined.write_slots().free(), 0);
    h.clock.advance(70.0);
    h.check_loop.enforce_deadlines();
    settle().await;
    assert_eq!(h.check_loop.running(), vec![writer]);
    assert!(h.check_loop.lease_of(waiter).is_none());
    hold.set();
    h.check_loop.wait_for(writer).await;
    assert_eq!(checks.joined.write_slots().free(), 1);
}

#[tokio::test]
async fn the_last_write_back_ends_the_lease_and_a_refused_one_does_not() {
    let _logging = Capture::install();
    for taken_over in [false, true] {
        let hold = Arc::new(Event::new());
        let journal: Journal = Arc::default();
        let check = claimed("m_1");
        let checks = in_memory_checks_with(
            &[("svc-write", &check)],
            &hold,
            |_| {},
            Some(journal.clone()),
            false,
        );
        let (request, lease) = check_request_and_lease(&checks, &check);
        let run = tokio::spawn({
            let checks = checks.clone();
            async move { checks.run(request).await }
        });
        for _ in 0..200 {
            if journal
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "finish_check")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            (lease.get().writing, lease.get().ended),
            (true, false),
            "taken over: {taken_over}"
        );
        if taken_over {
            checks.store.inner.edit(|tables| {
                for row in tables.rows_mut("monitors") {
                    struct_monitors_test_store::set(
                        row,
                        "lease_token",
                        Cell::Uuid(uuid::Uuid::new_v4().to_string()),
                    );
                }
            });
        }
        hold.set();
        let outcome = run.await.unwrap().unwrap();
        let after = lease.get();
        assert_eq!(
            (outcome.outcome.as_str(), after.writing, after.ended),
            if taken_over {
                ("refused", false, false)
            } else {
                ("completed", false, true)
            },
            "taken over: {taken_over}"
        );
    }
}

#[tokio::test]
async fn a_renewal_answered_after_its_check_ended_never_touches_the_monitors_next_check() {
    for renewed in [true, false] {
        let runner = Arc::new(IdleRunner::default());
        let h = harness(&["alpha"], runner.clone(), |_| {}).await;
        let (first, next) = (claimed("m_1"), claimed("m_1"));
        let (entered, answer) = (Arc::new(Event::new()), Arc::new(Event::new()));
        h.repository.with(|state| {
            state.rounds.insert(
                "alpha".into(),
                [
                    round(vec![first.clone()], Some(t0()), t0()),
                    round(vec![next.clone()], None, t0()),
                ]
                .into(),
            );
            if renewed {
                state
                    .renewed
                    .insert(first.lease_token, add_seconds(t0(), 81.0));
            }
            state.renew_hold = Some(answer.clone());
            state.renew_entered = Some(entered.clone());
        });
        h.check_loop.claim_round().await;
        settle().await;
        h.clock.advance(21.0);
        let renewal = tokio::spawn({
            let check_loop = h.check_loop.clone();
            async move { check_loop.renew_once().await }
        });
        for _ in 0..200 {
            if entered.is_set() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(entered.is_set(), "A's renewal was asked for");
        runner.release.set();
        h.check_loop.wait_for("m_1").await;
        settle().await;
        runner.release.clear();
        h.clock.advance(1.0);
        h.check_loop.claim_round().await;
        settle().await;
        assert_eq!(runner.started(), vec!["m_1", "m_1"]);
        let before = h.check_loop.lease_of("m_1").unwrap().get();
        let (logs, _guard) = Capture::install();
        answer.set();
        renewal.await.unwrap();
        settle().await;
        assert_eq!(
            (
                runner.cancelled(),
                logs.starting("monitor_evaluator.lease_lost")
            ),
            (Vec::<String>::new(), Vec::<String>::new()),
            "A renewed: {renewed}: B was cancelled"
        );
        assert!(
            h.repository.with(|state| state.live_reads.is_empty()),
            "A renewed: {renewed}"
        );
        assert_eq!(h.check_loop.running(), vec!["m_1"]);
        assert_eq!(
            h.check_loop.lease_of("m_1").map(|lease| lease.get()),
            Some(before),
            "A renewed: {renewed}: B's lease is B's"
        );
        runner.release.set();
        h.check_loop.wait_for_all().await;
    }
}
