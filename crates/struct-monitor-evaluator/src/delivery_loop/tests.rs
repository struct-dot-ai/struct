use std::sync::Arc;

use chrono::{TimeZone, Utc};

use super::*;
use crate::clock::ManualClock;
use crate::config::PIPELINE_EVALUATOR_RUST;
use crate::delivery::{Annotated, Annotation, Refusal};
use crate::fakes::logs::Capture;
use crate::fakes::{FakeRepository, FakeSender};
use crate::model::DELIVERY_ACTION_RESOLVED;
use crate::signals::RecordingMetrics;

const CONTEXT: &str = "example";

fn t0() -> Wall {
    Utc.with_ymd_and_hms(2026, 11, 10, 22, 0, 0)
        .single()
        .unwrap()
}

fn delivery(
    id: &str,
    action: &str,
    attempts: i32,
    created_at: Wall,
    uncertain: bool,
) -> ClaimedDelivery {
    ClaimedDelivery {
        id: id.to_string(),
        monitor_id: "m_demo1".to_string(),
        firing_id: "f_1".to_string(),
        action: action.to_string(),
        attempts,
        lease_token: uuid::Uuid::new_v4(),
        lease_until: add_seconds(created_at, 60.0),
        created_at,
        uncertain,
    }
}

fn row(id: &str) -> ClaimedDelivery {
    delivery(id, DELIVERY_ACTION_FIRING, 1, t0(), false)
}

struct Harness {
    clock: Arc<ManualClock>,
    repository: Arc<FakeRepository>,
    sender: Arc<FakeSender>,
    metrics: Arc<RecordingMetrics>,
    deliveries: Arc<DeliveryLoop>,
}

fn harness(now: Wall, rows: Vec<ClaimedDelivery>, sender: FakeSender) -> Harness {
    let clock = Arc::new(ManualClock::new(now));
    let repository = Arc::new(FakeRepository::with_clock(clock.clone()));
    repository.with(|state| state.delivery_rows = rows);
    let refresh = crate::fakes::ready(CONTEXT, clock.clone());
    let metrics = Arc::new(RecordingMetrics::default());
    let sender = Arc::new(sender);
    let deliveries = DeliveryLoop::for_owner(
        repository.clone(),
        sender.clone(),
        refresh,
        Arc::new(EvaluatorConfig {
            words: crate::fakes::WORDS,
            ..EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST)
        }),
        clock.clone(),
        Signals::new(Some(metrics.clone()), "evaluator-a"),
    );
    Harness {
        clock,
        repository,
        sender,
        metrics,
        deliveries,
    }
}

async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

fn finished(repository: &FakeRepository) -> Vec<(String, DeliveryStatus, Option<String>)> {
    repository.with(|state| state.finished_deliveries.clone())
}

fn retried(repository: &FakeRepository) -> Vec<(String, f64, String)> {
    repository.with(|state| state.retried.clone())
}

fn retry(error: &str, flagged_delayed: bool) -> Result<SendOutcome, SendError> {
    Ok(SendOutcome::Retry {
        error_kind: "retriable".into(),
        error: Some(error.into()),
        flagged_delayed,
    })
}

#[tokio::test]
async fn the_fast_path_sends_a_fresh_row_at_once_and_never_twice() {
    let h = harness(t0(), vec![row("d_1")], FakeSender::default());
    let (logs, _guard) = Capture::install();
    h.deliveries.hand_over(CONTEXT, &["d_1".to_string()]);
    h.deliveries.hand_over(CONTEXT, &["d_1".to_string()]);
    h.deliveries.take_handed().await;
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        h.repository.with(|state| state.delivery_claims[0].clone()),
        Some(vec!["d_1".to_string()])
    );
    let sent = h.sender.sent();
    assert_eq!(sent.len(), 1);
    let (context, sent_row, lease_until) = &sent[0];
    assert_eq!(
        (
            context.as_str(),
            sent_row.firing_id.as_str(),
            sent_row.action.as_str()
        ),
        (CONTEXT, "f_1", "DISPATCH_FIRING")
    );
    assert_eq!(*lease_until, add_seconds(t0(), 60.0));
    assert_eq!(
        finished(&h.repository),
        vec![("d_1".to_string(), DeliveryStatus::Delivered, None)]
    );
    assert_eq!(
        h.metrics.total(
            "monitor_delivery_attempts_total",
            &[("outcome", "delivered")]
        ),
        1.0
    );
    let line = logs
        .lines()
        .into_iter()
        .find(|line| {
            line.message
                .starts_with("monitor_evaluator.delivery_delivered")
        })
        .unwrap();
    assert_eq!(line.level, tracing::Level::INFO);
    assert_eq!(
        line.message,
        "monitor_evaluator.delivery_delivered context=example delivery=d_1 firing=f_1 action=DISPATCH_FIRING attempts=1 \
         reason=None recorded=True"
    );
}

#[tokio::test(start_paused = true)]
async fn a_handed_row_is_awaited_here_until_its_first_attempt_ends() {
    let _logging = Capture::install();
    let hold = Arc::new(crate::event::Event::new());
    let sender = FakeSender::default();
    *sender.hold.lock().unwrap() = Some(hold.clone());
    let h = harness(t0(), vec![row("d_1"), row("d_2")], sender);
    let awaited = |ids: &[&str]| {
        let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        h.deliveries.awaits_any(&ids)
    };
    let handed = ["d_1".to_string(), "d_gone".to_string()];
    h.deliveries.hand_over(CONTEXT, &handed);
    assert!(awaited(&["d_1"]) && awaited(&["d_gone"]), "both queued");
    h.deliveries.take_handed().await;
    settle().await;
    assert_eq!(h.sender.sent().len(), 1);
    assert!(awaited(&["d_1"]), "awaited while d_1's send is in flight");
    assert!(!awaited(&["d_gone"]), "the claim didn't take it");
    hold.set();
    settle().await;
    assert!(!awaited(&["d_1"]), "answered");
    assert_eq!(
        finished(&h.repository),
        vec![("d_1".to_string(), DeliveryStatus::Delivered, None)]
    );
    hold.clear();
    h.deliveries.hand_over(CONTEXT, &["d_2".to_string()]);
    h.deliveries.take_handed().await;
    settle().await;
    assert!(awaited(&["d_2"]));
    assert_eq!(h.deliveries.running(), vec!["d_2"]);
    assert!(!awaited(&["d_never"]));
    h.deliveries.stop_claiming();
    assert!(!awaited(&["d_2"]));
}

fn claims(repository: &FakeRepository) -> Vec<Option<Vec<String>>> {
    repository.with(|state| state.delivery_claims.clone())
}

async fn every_place_taken(h: &Harness) -> Vec<String> {
    h.deliveries.mark_polled(CONTEXT);
    let busy: Vec<String> = (1..=4).map(|n| format!("d_{n}")).collect();
    h.deliveries.hand_over(CONTEXT, &busy);
    h.deliveries.take_handed().await;
    settle().await;
    assert_eq!(h.deliveries.running(), busy);
    assert_eq!(h.deliveries.free_places(), 0);
    busy
}

#[tokio::test(start_paused = true)]
async fn rows_handed_over_with_no_free_place_take_the_next_ones_ahead_of_the_polls_but_theirs() {
    let _logging = Capture::install();
    let hold = Arc::new(crate::event::Event::new());
    let sender = FakeSender::default();
    *sender.hold.lock().unwrap() = Some(hold.clone());
    let mut rows: Vec<ClaimedDelivery> = (1..=4).map(|n| row(&format!("d_{n}"))).collect();
    rows.push(row("d_pending"));
    let queued: Vec<String> = (1..=4).map(|n| format!("d_q{n}")).collect();
    rows.extend(queued.iter().map(|id| row(id)));
    let h = harness(t0(), rows, sender);
    every_place_taken(&h).await;
    h.deliveries.hand_over(CONTEXT, &queued);
    h.deliveries.take_handed().await;
    assert_eq!(claims(&h.repository).len(), 1, "no place: nothing claimed");
    assert_eq!(h.deliveries.queued(), 4);
    assert!(
        h.deliveries.awaits_any(&queued[..1]),
        "a queued row is awaited"
    );
    hold.set();
    settle().await;
    assert_eq!(h.deliveries.free_places(), 4);
    assert_eq!(h.deliveries.sleep_seconds(), 0.0);
    h.deliveries.take_handed().await;
    assert_eq!(claims(&h.repository)[1], Some(queued[..3].to_vec()));
    assert_eq!(h.deliveries.queued(), 1);
    h.deliveries.poll_due().await;
    assert_eq!(claims(&h.repository)[2], None, "the due poll's place");
    assert_eq!(h.deliveries.free_places(), 0);
    settle().await;
    assert!(
        !h.deliveries.awaits_any(&queued[..1]),
        "its attempt has ended"
    );
    settle().await;
    h.deliveries.take_handed().await;
    settle().await;
    assert_eq!(claims(&h.repository)[3], Some(queued[3..].to_vec()));
    let mut delivered: Vec<String> = finished(&h.repository)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    delivered.sort();
    assert_eq!(
        delivered,
        vec![
            "d_1",
            "d_2",
            "d_3",
            "d_4",
            "d_pending",
            "d_q1",
            "d_q2",
            "d_q3",
            "d_q4"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn the_queue_of_handed_rows_is_bounded_and_shutdown_empties_it() {
    let _logging = Capture::install();
    let hold = Arc::new(crate::event::Event::new());
    let sender = FakeSender::default();
    *sender.hold.lock().unwrap() = Some(hold.clone());
    let h = harness(
        t0(),
        (1..=4).map(|n| row(&format!("d_{n}"))).collect(),
        sender,
    );
    every_place_taken(&h).await;
    let handed: Vec<String> = (0..=HANDED_ROWS_CAP).map(|n| format!("d_q{n}")).collect();
    h.deliveries.hand_over(CONTEXT, &handed);
    h.deliveries.take_handed().await;
    assert_eq!(h.deliveries.queued(), HANDED_ROWS_CAP);
    assert!(
        !h.deliveries.awaits_any(&handed[HANDED_ROWS_CAP..]),
        "the row past the bound is not awaited"
    );
    assert!(h.deliveries.awaits_any(&handed[..1]));
    h.deliveries.stop_claiming();
    assert!(
        !h.deliveries.awaits_any(&handed[..1]),
        "shutdown: nothing awaited"
    );
    assert_eq!(h.deliveries.queued(), 0);
    hold.set();
    settle().await;
    h.deliveries.take_handed().await;
    assert_eq!(claims(&h.repository).len(), 1, "nothing queued is claimed");
}

#[tokio::test]
async fn a_failed_send_retries_on_stre7146s_schedule_flags_15_minutes_once_and_exhausts_at_24_hours(
) {
    let schedule: Vec<f64> = (1..9)
        .map(|attempts| next_attempt_in(attempts, 0.0, true))
        .collect();
    assert_eq!(
        schedule,
        vec![5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 900.0, 900.0]
    );
    assert_eq!(next_attempt_in(6, 600.0, false), 300.0);
    assert!((next_attempt_in(7, 800.0, false) - 100.0).abs() < 1e-9);
    assert!((next_attempt_in(40, 86_000.0, true) - 400.0).abs() < 1e-9);

    let h = harness(
        add_seconds(t0(), 16.0 * 60.0),
        vec![delivery("d_1", DELIVERY_ACTION_FIRING, 8, t0(), false)],
        FakeSender::answering(vec![retry("Slack 503", false)]),
    );
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    settle().await;
    let notes = h.sender.notes();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].mark == Annotation::Delayed && notes[0].row.id == "d_1");
    assert!(notes[0].error_kind.is_none() && notes[0].error.is_none());
    assert_eq!(
        notes[0].lease_until,
        add_seconds(add_seconds(t0(), 16.0 * 60.0), 60.0)
    );
    assert_eq!(
        retried(&h.repository),
        vec![("d_1".to_string(), 900.0, "retriable".to_string())]
    );
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_retriable"),
        vec!["monitor_evaluator.delivery_retriable context=example delivery=d_1 action=DISPATCH_FIRING attempts=8: Slack 503"]
    );
    let flagged = serde_json::json!({"notification_errors": [{"category": "delayed", "reason": format!("DISPATCH_FIRING: {}", delayed_note("d_1"))}]});
    assert!(already_flagged_delayed(&flagged, "d_1") && !already_flagged_delayed(&flagged, "d_2"));

    let h = harness(
        add_seconds(t0(), 24.0 * 3600.0 + 1.0),
        vec![delivery("d_1", DELIVERY_ACTION_FIRING, 99, t0(), false)],
        FakeSender::answering(vec![retry("Slack 503", true)]),
    );
    *h.sender.events.lock().unwrap() = Some(h.repository.clone());
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        h.repository.with(|state| state.events.clone()),
        vec!["mark:d_1".to_string(), "finish:d_1".to_string()]
    );
    assert_eq!(
        finished(&h.repository),
        vec![(
            "d_1".to_string(),
            DeliveryStatus::Exhausted,
            Some("retriable".to_string())
        )]
    );
    let notes = h.sender.notes();
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0].mark == Annotation::Exhausted
            && notes[0].error_kind.as_deref() == Some("retriable")
            && notes[0].error.as_deref() == Some("Slack 503")
    );
    assert_eq!(
        h.metrics.total(
            "monitor_delivery_attempts_total",
            &[("outcome", "exhausted")]
        ),
        1.0
    );
}

#[tokio::test]
async fn a_retry_is_polled_at_its_own_time_not_held_to_the_30_second_backstop() {
    let _logging = Capture::install();
    let h = harness(
        t0(),
        vec![row("d_1")],
        FakeSender::answering(vec![retry("Slack 503", false)]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        retried(&h.repository),
        vec![("d_1".to_string(), 5.0, "retriable".to_string())]
    );
    h.deliveries.poll_due().await;
    assert!(retried(&h.repository).len() == 1 && h.deliveries.running().is_empty());
    assert!((h.deliveries.sleep_seconds() - 5.05).abs() < 1e-9);
    h.clock.advance(5.05);
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(retried(&h.repository).len(), 2);
    assert!(h.deliveries.sleep_seconds() <= 30.0);
}

#[tokio::test]
async fn a_receivers_retry_after_holds_the_next_attempt_back() {
    let after = |seconds: f64| {
        Ok(SendOutcome::RetryAfter {
            error_kind: "rate_limited".into(),
            error: Some("Slack 429".into()),
            retry_after_seconds: seconds,
        })
    };
    let h = harness(
        t0(),
        vec![row("d_1")],
        FakeSender::answering(vec![after(42.0)]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        retried(&h.repository),
        vec![("d_1".to_string(), 42.0, "rate_limited".to_string())]
    );
    let h = harness(
        t0(),
        vec![row("d_1")],
        FakeSender::answering(vec![after(1.0)]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        retried(&h.repository),
        vec![("d_1".to_string(), 5.0, "rate_limited".to_string())]
    );
    let queued = add_seconds(t0(), -(DISPATCH_RETRY_WINDOW_SECONDS - 10.0));
    let h = harness(
        t0(),
        vec![delivery("d_2", DELIVERY_ACTION_FIRING, 3, queued, false)],
        FakeSender::answering(vec![after(42.0)]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert!(retried(&h.repository).is_empty());
    assert_eq!(
        finished(&h.repository),
        vec![(
            "d_2".to_string(),
            DeliveryStatus::Exhausted,
            Some("rate_limited".to_string())
        )]
    );
}

#[tokio::test]
async fn a_row_the_sender_drops_is_finished_dropped_with_its_reason_and_an_all_clear_is_delivered()
{
    let _logging = Capture::install();
    let h = harness(
        t0(),
        vec![row("d_1")],
        FakeSender::answering(vec![Ok(SendOutcome::Dropped {
            reason: "closed_manually".into(),
        })]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        finished(&h.repository),
        vec![(
            "d_1".to_string(),
            DeliveryStatus::Dropped,
            Some("closed_manually".to_string())
        )]
    );
    let h = harness(
        t0(),
        vec![delivery("d_2", DELIVERY_ACTION_RESOLVED, 1, t0(), false)],
        FakeSender::default(),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        finished(&h.repository),
        vec![("d_2".to_string(), DeliveryStatus::Delivered, None)]
    );
    assert!(
        DeliveryLoop::is_page(DELIVERY_ACTION_FIRING)
            && !DeliveryLoop::is_page(DELIVERY_ACTION_RESOLVED)
    );
}

#[tokio::test]
async fn an_uncertain_delivery_is_counted_and_a_paused_context_drops_its_row() {
    let h = harness(
        t0(),
        vec![delivery("d_1", DELIVERY_ACTION_FIRING, 2, t0(), true)],
        FakeSender::default(),
    );
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        h.metrics.total(
            "monitor_delivery_uncertain_total",
            &[("action", "DISPATCH_FIRING")]
        ),
        1.0
    );
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_uncertain").len(),
        1
    );
    let h = harness(
        t0(),
        vec![row("d_2")],
        FakeSender::answering(vec![Ok(SendOutcome::Dropped {
            reason: "context_paused".into(),
        })]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        finished(&h.repository),
        vec![(
            "d_2".to_string(),
            DeliveryStatus::Dropped,
            Some("context_paused".to_string())
        )]
    );
    let unavailable = Ok(SendOutcome::Retry {
        error_kind: "context_unavailable".into(),
        error: None,
        flagged_delayed: false,
    });
    let h = harness(
        t0(),
        vec![row("d_3")],
        FakeSender::answering(vec![unavailable]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(retried(&h.repository)[0].2, "context_unavailable");
    assert!(finished(&h.repository).is_empty());
}

#[tokio::test]
async fn a_send_refused_for_too_little_lease_renews_and_asks_again() {
    let _logging = Capture::install();
    let h = harness(
        t0(),
        vec![row("d_1")],
        FakeSender::answering(vec![
            Ok(SendOutcome::Refused(Refusal::LeaseTooShort)),
            Ok(SendOutcome::Delivered),
        ]),
    );
    h.clock.advance(30.0);
    h.deliveries.poll_due().await;
    settle().await;
    let sent = h.sender.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].2, add_seconds(h.clock.now(), 60.0));
    assert_eq!(
        finished(&h.repository),
        vec![("d_1".to_string(), DeliveryStatus::Delivered, None)]
    );
}

#[tokio::test]
async fn a_send_that_never_reached_the_server_is_retried_and_one_without_an_answer_is_left_to_its_lease(
) {
    let _logging = Capture::install();
    let h = harness(
        t0(),
        vec![row("d_1")],
        FakeSender::answering(vec![Err(SendError::NotSent("connection refused".into()))]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        retried(&h.repository),
        vec![("d_1".to_string(), 5.0, "retriable".to_string())]
    );

    let h = harness(
        t0(),
        vec![row("d_2")],
        FakeSender::answering(vec![Err(SendError::Unknown(
            "timed out after the request was sent".into(),
        ))]),
    );
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    settle().await;
    assert!(finished(&h.repository).is_empty() && retried(&h.repository).is_empty());
    assert!(h
        .repository
        .with(|state| state.leased.contains("d_2") && state.released_deliveries.is_empty()));
    assert!(h.deliveries.running().is_empty());
    let failed = logs
        .lines()
        .into_iter()
        .find(|line| {
            line.message
                .starts_with("monitor_evaluator.delivery_failed")
        })
        .unwrap();
    assert_eq!(
        failed.message,
        "monitor_evaluator.delivery_failed context=example delivery=d_2"
    );
    assert_eq!(
        failed.fields,
        vec![(
            "exception.message".to_string(),
            "timed out after the request was sent".to_string()
        )]
    );
}

#[tokio::test]
async fn renewals_extend_the_lease_a_send_is_asked_under_and_say_when_one_is_lost() {
    let hold = Arc::new(crate::event::Event::new());
    let sender = FakeSender::default();
    *sender.hold.lock().unwrap() = Some(hold.clone());
    let h = harness(t0(), vec![row("d_1")], sender);
    h.deliveries.poll_due().await;
    settle().await;
    h.clock.advance(20.0);
    h.deliveries.renew_once().await;
    assert_eq!(
        h.deliveries.lease_until("d_1"),
        Some(add_seconds(h.clock.now(), 60.0))
    );
    h.repository
        .with(|state| state.delivery_renewed = Some(Default::default()));
    let (logs, _guard) = Capture::install();
    h.clock.advance(20.0);
    h.deliveries.renew_once().await;
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_lease_lost"),
        vec!["monitor_evaluator.delivery_lease_lost context=example delivery=d_1"]
    );
    hold.set();
    settle().await;
}

#[tokio::test]
async fn a_sender_frozen_past_its_lease_that_resumes_without_an_answer_logs_the_lease_lost_as_python(
) {
    for renewal_first in [false, true] {
        let hold = Arc::new(crate::event::Event::new());
        let sender = FakeSender::answering(vec![Err(SendError::Unknown(
            "no answer by the lease's end".into(),
        ))]);
        *sender.hold.lock().unwrap() = Some(hold.clone());
        let h = harness(t0(), vec![row("d_1")], sender);
        let (logs, _guard) = Capture::install();
        h.deliveries.poll_due().await;
        settle().await;
        h.clock.advance(61.0);
        if renewal_first {
            h.repository
                .with(|state| state.delivery_renewed = Some(Default::default()));
            h.deliveries.renew_once().await;
        }
        hold.set();
        settle().await;
        let lines: Vec<(tracing::Level, String)> = logs
            .lines()
            .into_iter()
            .filter(|line| line.message.starts_with("monitor_evaluator.delivery_"))
            .map(|line| (line.level, line.message))
            .collect();
        assert_eq!(
            lines,
            vec![(
                tracing::Level::WARN,
                "monitor_evaluator.delivery_lease_lost context=example delivery=d_1".to_string()
            )],
            "a renewal pass first: {renewal_first}"
        );
        assert!(finished(&h.repository).is_empty() && retried(&h.repository).is_empty());
        assert!(h
            .repository
            .with(|state| state.released_deliveries.is_empty()));
        assert!(h.deliveries.running().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_claim_answered_after_the_drain_began_hands_its_rows_back_unsent() {
    let h = harness(t0(), vec![row("d_late")], FakeSender::default());
    let hold = Arc::new(crate::event::Event::new());
    h.repository
        .with(|state| state.delivery_claim_hold = Some(hold.clone()));
    let poll = tokio::spawn({
        let deliveries = h.deliveries.clone();
        async move { deliveries.poll_due().await }
    });
    settle().await;
    let (logs, _guard) = Capture::install();
    let drain = tokio::spawn({
        let (deliveries, deadline) = (h.deliveries.clone(), h.clock.monotonic() + 240.0);
        async move { deliveries.drain(deadline).await }
    });
    settle().await;
    assert!(
        !drain.is_finished(),
        "the drain waits for the claim in flight"
    );
    hold.set();
    drain.await.unwrap();
    poll.await.unwrap();
    assert!(
        h.sender.sent().is_empty(),
        "nothing sent after the drain began"
    );
    assert!(h.deliveries.running().is_empty());
    assert_eq!(
        h.repository.with(|state| state.released_deliveries.clone()),
        vec![("d_late".to_string(), false)]
    );
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_claimed_after_stop"),
        vec!["monitor_evaluator.delivery_claimed_after_stop context=example released=1: a claim sent before \
              shutdown began returned after it; its rows were handed back unsent, not started"]
    );
}

#[tokio::test]
async fn shutdown_releases_a_row_whose_send_never_started_but_leaves_a_send_in_flight_to_its_lease()
{
    let hold = Arc::new(crate::event::Event::new());
    let sender = FakeSender::default();
    *sender.hold.lock().unwrap() = Some(hold.clone());
    let h = harness(t0(), vec![row("d_1")], sender);
    h.deliveries.poll_due().await;
    settle().await;
    h.repository
        .with(|state| state.delivery_rows.push(row("d_2")));
    h.deliveries.hand_over(CONTEXT, &["d_2".to_string()]);
    h.deliveries.take_handed().await;
    let (logs, _guard) = Capture::install();
    h.deliveries.drain(h.clock.monotonic()).await;
    assert_eq!(
        h.repository.with(|state| state.released_deliveries.clone()),
        vec![("d_2".to_string(), false)]
    );
    assert_eq!(h.sender.sent().len(), 1);
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_release_skipped")
            .len(),
        1
    );
    assert!(h.deliveries.running().is_empty());
    h.deliveries.hand_over(CONTEXT, &["d_3".to_string()]);
    h.deliveries.take_handed().await;
    assert_eq!(h.repository.with(|state| state.delivery_claims.len()), 2);
}

#[tokio::test]
async fn a_failed_delivery_claim_backs_off_and_retries_the_context_later() {
    let h = harness(t0(), vec![row("d_1")], FakeSender::default());
    h.repository
        .with(|state| state.delivery_claim_error = Some("Postgres is down".into()));
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    assert!(!h.deliveries.claims_ok());
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_claim_failed")
            .len(),
        1
    );
    h.deliveries.poll_due().await;
    assert_eq!(h.repository.with(|state| state.delivery_claims.len()), 1);
    h.repository.with(|state| state.delivery_claim_error = None);
    h.clock.advance(2.0);
    h.deliveries.poll_due().await;
    settle().await;
    assert!(h.deliveries.claims_ok());
    assert_eq!(finished(&h.repository).len(), 1);
}

#[tokio::test]
async fn each_refusal_records_nothing_and_an_expired_lease_is_handed_back_unsent() {
    for (refusal, released) in [
        (Refusal::LeaseExpired, vec![("d_1".to_string(), false)]),
        (Refusal::LeaseNotHeld, vec![]),
        (Refusal::NotPending, vec![]),
        (Refusal::NotFound, vec![]),
    ] {
        let h = harness(
            t0(),
            vec![row("d_1")],
            FakeSender::answering(vec![Ok(SendOutcome::Refused(refusal))]),
        );
        h.deliveries.poll_due().await;
        settle().await;
        assert!(
            finished(&h.repository).is_empty() && retried(&h.repository).is_empty(),
            "{refusal:?}"
        );
        assert_eq!(
            h.repository.with(|state| state.released_deliveries.clone()),
            released,
            "{refusal:?}"
        );
        assert!(h.deliveries.running().is_empty());
        assert_eq!(h.sender.sent().len(), 1, "{refusal:?}: asked once");
        assert_eq!(
            h.repository.with(|state| state.delivery_renewals),
            0,
            "{refusal:?}"
        );
    }
}

fn six_rows() -> (Vec<String>, Vec<ClaimedDelivery>) {
    let ids: Vec<String> = (1..=6).map(|n| format!("d_{n}")).collect();
    let rows = ids.iter().map(|id| row(id)).collect();
    (ids, rows)
}

#[tokio::test]
async fn a_delivery_claim_that_leases_more_than_it_asked_for_is_logged_at_error_counted_and_sent() {
    let (ids, rows) = six_rows();
    let h = harness(t0(), rows, FakeSender::default());
    h.repository.with(|state| state.delivery_claim_extra = 2);
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    settle().await;
    settle().await;
    let over: Vec<(tracing::Level, String)> = logs
        .lines()
        .into_iter()
        .filter(|line| {
            line.message
                .starts_with("monitor_evaluator.delivery_claim_over_limit")
        })
        .map(|line| (line.level, line.message))
        .collect();
    assert_eq!(
        over,
        vec![(
            tracing::Level::ERROR,
            format!(
                "monitor_evaluator.delivery_claim_over_limit context={CONTEXT} replica=evaluator-a asked=4 \
                 leased=6: a committed delivery claim leased more rows than it asked for; its rows are \
                 handled like any claim's"
            )
        )]
    );
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_delivery_claim_over_limit_total",
            &[("evaluation_context", CONTEXT)]
        ),
        1.0
    );
    let finished = finished(&h.repository);
    assert!(finished
        .iter()
        .all(|(_, status, _)| *status == DeliveryStatus::Delivered));
    let mut sent: Vec<String> = finished.into_iter().map(|(id, _, _)| id).collect();
    sent.sort();
    assert_eq!(sent, ids);
}

#[tokio::test]
async fn delivery_claims_within_their_limit_report_nothing() {
    let (_, rows) = six_rows();
    let h = harness(t0(), rows, FakeSender::default());
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        finished(&h.repository).len(),
        4,
        "the first claim takes its 4 places"
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(finished(&h.repository).len(), 6);
    assert!(logs
        .starting("monitor_evaluator.delivery_claim_over_limit")
        .is_empty());
    assert_eq!(
        h.metrics.total(
            "monitor_evaluator_delivery_claim_over_limit_total",
            &[("evaluation_context", CONTEXT)]
        ),
        0.0
    );
}

#[tokio::test]
async fn an_uncertain_row_past_24_hours_is_finished_exhausted_without_asking_for_the_mark_again() {
    let h = harness(
        add_seconds(t0(), 24.0 * 3600.0 + 1.0),
        vec![delivery("d_1", DELIVERY_ACTION_FIRING, 99, t0(), true)],
        FakeSender::answering(vec![retry("Slack 503", true)]),
    );
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        finished(&h.repository),
        vec![(
            "d_1".to_string(),
            DeliveryStatus::Exhausted,
            Some("retriable".to_string())
        )]
    );
    assert!(h.sender.notes().is_empty(), "no second exhausted request");
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_annotate_skipped")
            .len(),
        1
    );
}

#[tokio::test]
async fn a_lease_still_too_short_after_its_renewal_is_retried_not_asked_a_third_time() {
    let h = harness(
        t0(),
        vec![row("d_1")],
        FakeSender::answering(vec![Ok(SendOutcome::Refused(Refusal::LeaseTooShort))]),
    );
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(h.sender.sent().len(), 2);
    assert_eq!(
        retried(&h.repository),
        vec![("d_1".to_string(), 5.0, "retriable".to_string())]
    );
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_lease_too_short")
            .len(),
        1
    );
}

#[tokio::test]
async fn a_send_the_server_never_saw_asks_no_mark_and_a_failed_mark_never_blocks_the_outcome() {
    let _logging = Capture::install();
    let h = harness(
        add_seconds(t0(), 16.0 * 60.0),
        vec![delivery("d_1", DELIVERY_ACTION_FIRING, 8, t0(), false)],
        FakeSender::answering(vec![Err(SendError::NotSent(
            "the API server could not be reached: connection refused".into(),
        ))]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert!(h.sender.notes().is_empty());
    assert_eq!(
        retried(&h.repository),
        vec![("d_1".to_string(), 900.0, "retriable".to_string())]
    );
    assert!(h
        .repository
        .with(|state| state.released_deliveries.is_empty()));

    let sender = FakeSender::answering(vec![retry("Slack 503", false)]);
    *sender.note_answers.lock().unwrap() =
        vec![Err("the API server answered 502".to_string())].into();
    let h = harness(
        add_seconds(t0(), 16.0 * 60.0),
        vec![delivery("d_1", DELIVERY_ACTION_FIRING, 8, t0(), false)],
        sender,
    );
    let (logs, _guard) = Capture::install();
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(retried(&h.repository).len(), 1);
    assert_eq!(
        logs.starting("monitor_evaluator.delivery_annotate_failed")
            .len(),
        1
    );

    let sender = FakeSender::answering(vec![retry("Slack 503", true)]);
    *sender.note_answers.lock().unwrap() =
        vec![Ok(Annotated::Refused(Refusal::LeaseExpired))].into();
    let h = harness(
        add_seconds(t0(), 24.0 * 3600.0 + 1.0),
        vec![delivery("d_1", DELIVERY_ACTION_FIRING, 99, t0(), false)],
        sender,
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(
        finished(&h.repository),
        vec![(
            "d_1".to_string(),
            DeliveryStatus::Exhausted,
            Some("retriable".to_string())
        )]
    );
}

#[tokio::test]
async fn a_send_refused_shutting_down_or_unavailable_is_asked_again_then_retried() {
    let _logging = Capture::install();
    let h = harness(
        t0(),
        vec![row("d_1")],
        FakeSender::answering(vec![
            Ok(SendOutcome::Refused(Refusal::ShuttingDown)),
            Ok(SendOutcome::Delivered),
        ]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(h.sender.sent().len(), 2);
    assert_eq!(
        finished(&h.repository),
        vec![("d_1".to_string(), DeliveryStatus::Delivered, None)]
    );

    let h = harness(
        t0(),
        vec![row("d_2")],
        FakeSender::answering(vec![Ok(SendOutcome::Refused(Refusal::ShuttingDown))]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(h.sender.sent().len(), 4);
    assert_eq!(
        retried(&h.repository),
        vec![("d_2".to_string(), 5.0, "retriable".to_string())]
    );
    assert!(h.clock.slept().iter().all(|seconds| *seconds != 1.0));

    let h = harness(
        t0(),
        vec![row("d_3")],
        FakeSender::answering(vec![Ok(SendOutcome::Refused(Refusal::Unavailable))]),
    );
    h.deliveries.poll_due().await;
    settle().await;
    assert_eq!(h.sender.sent().len(), 3);
    assert_eq!(
        h.clock
            .slept()
            .iter()
            .filter(|seconds| **seconds == 1.0)
            .count(),
        2
    );
    assert_eq!(retried(&h.repository)[0].2, "retriable");
    assert!(h
        .repository
        .with(|state| state.released_deliveries.is_empty()));
}

#[tokio::test]
async fn a_mark_refused_shutting_down_or_unavailable_is_asked_once_more() {
    let _logging = Capture::install();
    for refusal in [Refusal::ShuttingDown, Refusal::Unavailable] {
        let sender = FakeSender::answering(vec![retry("Slack 503", false)]);
        *sender.note_answers.lock().unwrap() =
            vec![Ok(Annotated::Refused(refusal)), Ok(Annotated::Written)].into();
        let h = harness(
            add_seconds(t0(), 16.0 * 60.0),
            vec![delivery("d_1", DELIVERY_ACTION_FIRING, 8, t0(), false)],
            sender,
        );
        h.deliveries.poll_due().await;
        settle().await;
        let notes = h.sender.notes();
        assert_eq!(notes.len(), 2, "{refusal:?}");
        assert!(notes.iter().all(|note| note.mark == Annotation::Delayed));
        assert_eq!(retried(&h.repository).len(), 1);
    }
}

#[tokio::test]
async fn a_renewal_answered_after_its_attempt_ended_never_touches_the_rows_next_lease() {
    let _logging = Capture::install();
    for renewed in [true, false] {
        let hold = Arc::new(crate::event::Event::new());
        let sender = FakeSender::answering(vec![
            retry("Slack 503", true),
            Err(SendError::Unknown("no answer by the lease's end".into())),
        ]);
        *sender.hold.lock().unwrap() = Some(hold.clone());
        let h = harness(t0(), vec![row("d_1")], sender);
        h.deliveries.poll_due().await;
        settle().await;
        let answer = Arc::new(crate::event::Event::new());
        h.repository.with(|state| {
            state.delivery_renew_hold = Some(answer.clone());
            if !renewed {
                state.delivery_renewed = Some(HashSet::new());
            }
        });
        h.clock.advance(21.0);
        let renewal = tokio::spawn({
            let deliveries = h.deliveries.clone();
            async move { deliveries.renew_once().await }
        });
        settle().await;
        assert_eq!(h.repository.with(|state| state.delivery_renewals), 1);
        hold.set();
        settle().await;
        hold.clear();
        assert_eq!(retried(&h.repository).len(), 1);
        h.clock.advance(5.05);
        h.deliveries.poll_due().await;
        settle().await;
        assert_eq!(h.deliveries.running(), vec!["d_1"]);
        assert_eq!(h.sender.sent().len(), 2);
        let lease_until = h.deliveries.lease_until("d_1");
        let (logs, _guard) = Capture::install();
        answer.set();
        renewal.await.unwrap();
        assert_eq!(
            h.deliveries.lease_until("d_1"),
            lease_until,
            "first token renewed: {renewed}"
        );
        hold.set();
        settle().await;
        let lines: Vec<String> = logs
            .lines()
            .into_iter()
            .filter(|line| line.message.starts_with("monitor_evaluator.delivery_"))
            .map(|line| line.message)
            .collect();
        assert_eq!(
            lines,
            vec!["monitor_evaluator.delivery_failed context=example delivery=d_1".to_string()],
            "first token renewed: {renewed}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn hand_over_cannot_queue_or_send_a_row_for_a_different_schema() {
    let _logging = Capture::install();
    let h = harness(t0(), vec![row("d_late")], FakeSender::default());
    let ids = vec!["d_late".to_string()];
    for i in 0..64 {
        h.deliveries.hand_over(&format!("other_{i}"), &ids);
        assert_eq!(h.deliveries.kept(), [0, 0, 0]);
    }
    assert!(!h.deliveries.awaits_any(&ids));
    h.deliveries.take_handed().await;
    assert_eq!(h.deliveries.queued(), 0);
    assert!(h.repository.with(|s| s.delivery_claims.is_empty()));
    assert!(h.sender.sent.lock().unwrap().is_empty());
    h.deliveries.hand_over(CONTEXT, &ids);
    assert!(h.deliveries.awaits_any(&ids));
    h.deliveries.take_handed().await;
    settle().await;
    assert_eq!(h.sender.sent.lock().unwrap().len(), 1);
    assert!(!h.deliveries.awaits_any(&ids));
}
const SEND_SECONDS: f64 = 1.0;

struct SteadyReceiver {
    since: tokio::time::Instant,
    sends: std::sync::Mutex<Vec<(String, f64)>>,
}

impl SteadyReceiver {
    fn sent_at(&self, id: &str) -> Vec<f64> {
        let sends = self.sends.lock().unwrap();
        sends
            .iter()
            .filter(|(sent, _)| sent == id)
            .map(|(_, at)| *at)
            .collect()
    }
}

impl DeliverySender for SteadyReceiver {
    fn send(
        &self,
        _key: String,
        row: ClaimedDelivery,
        _lease_until: Wall,
    ) -> futures::future::BoxFuture<'_, Result<SendOutcome, SendError>> {
        let at = self.since.elapsed().as_secs_f64();
        let retried = row.id == "d_retry" && self.sent_at("d_retry").is_empty();
        self.sends.lock().unwrap().push((row.id.clone(), at));
        Box::pin(async move {
            tokio::time::sleep(seconds(SEND_SECONDS)).await;
            if retried {
                retry("Slack 503", true)
            } else {
                Ok(SendOutcome::Delivered)
            }
        })
    }

    fn annotate(
        &self,
        _note: crate::delivery::DeliveryNote,
    ) -> futures::future::BoxFuture<'_, Result<Annotated, String>> {
        Box::pin(async { Ok(Annotated::Written) })
    }
}

#[tokio::test(start_paused = true)]
async fn sustained_hand_overs_leave_room_for_due_rows_on_the_same_installation() {
    let _logging = Capture::install();
    let clock: Arc<dyn Clock> = Arc::new(crate::clock::SystemClock::new());
    let repository = Arc::new(FakeRepository::with_clock(clock.clone()));
    let add_row = {
        let (repository, clock) = (repository.clone(), clock.clone());
        move |id: &str, context: &str| {
            let now = clock.now();
            repository.with(|state| {
                state
                    .delivery_rows
                    .push(delivery(id, DELIVERY_ACTION_FIRING, 0, now, false));
                state
                    .delivery_contexts
                    .insert(id.to_string(), context.to_string());
            });
        }
    };
    add_row("d_retry", CONTEXT);
    let refresh = crate::fakes::ready(CONTEXT, clock.clone());
    add_row("d_orphan", CONTEXT);
    repository.with(|state| {
        state
            .not_before
            .insert("d_orphan".into(), clock.monotonic() + 30.0);
    });
    let receiver = Arc::new(SteadyReceiver {
        since: tokio::time::Instant::now(),
        sends: Default::default(),
    });
    let deliveries = DeliveryLoop::for_owner(
        repository.clone(),
        receiver.clone(),
        refresh,
        Arc::new(EvaluatorConfig {
            words: crate::fakes::WORDS,
            ..EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST)
        }),
        clock.clone(),
        Signals::new(None, "evaluator-a"),
    );
    let looping = tokio::spawn(deliveries.clone().run());
    let queue_lengths: Arc<std::sync::Mutex<Vec<(f64, usize)>>> = Arc::default();
    let handing = tokio::spawn({
        let (deliveries, add_row, lengths) =
            (deliveries.clone(), add_row.clone(), queue_lengths.clone());
        let since = receiver.since;
        async move {
            for n in 0..1000 {
                tokio::time::sleep(seconds(0.25)).await;
                let ids = [format!("d_busy_{n}_a"), format!("d_busy_{n}_b")];
                for id in &ids {
                    add_row(id, CONTEXT);
                }
                deliveries.hand_over(CONTEXT, &ids);
                let at = since.elapsed().as_secs_f64();
                lengths.lock().unwrap().push((at, deliveries.queued()));
            }
        }
    });
    tokio::time::sleep(seconds(2.0)).await;
    assert!(receiver.sent_at("d_orphan").is_empty());
    tokio::time::sleep(seconds(31.0)).await;
    handing.abort();
    deliveries.stop_claiming();
    let _ = looping.await;
    let lengths = queue_lengths.lock().unwrap().clone();
    assert!(
        lengths
            .iter()
            .filter(|(at, _)| *at >= 1.0)
            .all(|(_, queued)| *queued > 0),
        "the queue held rows throughout: {lengths:?}"
    );
    let retry_due = SEND_SECONDS + 5.0;
    let retried = receiver.sent_at("d_retry");
    assert!(
        retried == [0.0, retry_due],
        "d_retry asked for at {retried:?}: its retry falls due at {retry_due} s"
    );
    let found = receiver.sent_at("d_orphan");
    assert!(
        found.len() == 1 && (30.0..=30.0 + 2.0 * SEND_SECONDS).contains(&found[0]),
        "d_orphan asked for at {found:?}: the unhanded row falls due at 30 s"
    );
    let busy = receiver
        .sends
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, at)| id.starts_with("d_busy_") && (10.0..30.0).contains(at))
        .count();
    assert!(busy >= 60, "{busy} handed rows sent from 10 s to 30 s");
}
