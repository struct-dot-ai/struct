use std::sync::Arc;

use chrono::{TimeZone, Utc};

use super::*;
use crate::clock::ManualClock;
use crate::config::PIPELINE_EVALUATOR_RUST;
use crate::event::Event;
use crate::fakes::logs::Capture;
use crate::fakes::{FakeCleanup, FakeRepository};

fn t0() -> Wall {
    Utc.with_ymd_and_hms(2026, 11, 10, 22, 0, 0)
        .single()
        .unwrap()
}

type Handed = Arc<Mutex<Vec<(String, Vec<String>)>>>;

struct Harness {
    repository: Arc<FakeRepository>,
    steps: Arc<FakeCleanup>,
    handed: Handed,
    housekeeping: Arc<Housekeeping>,
}

fn harness() -> Harness {
    let clock = Arc::new(ManualClock::new(t0()));
    let repository = Arc::new(FakeRepository::with_clock(clock.clone()));
    let refresh = crate::fakes::ready("alpha", clock.clone());
    let steps = Arc::new(FakeCleanup::default());
    let handed = Arc::new(Mutex::new(Vec::new()));
    let hand_over: HandOver = {
        let handed = handed.clone();
        Arc::new(move |context: &str, ids: &[String]| {
            handed
                .lock()
                .unwrap()
                .push((context.to_string(), ids.to_vec()));
        })
    };
    let housekeeping = Housekeeping::for_owner(
        repository.clone(),
        refresh,
        steps.clone(),
        hand_over,
        Arc::new(EvaluatorConfig {
            words: crate::fakes::WORDS,
            ..EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST)
        }),
        clock,
    );
    Harness {
        repository,
        steps,
        handed,
        housekeeping,
    }
}

#[tokio::test]
async fn the_job_runs_only_when_due_and_this_replica_gets_its_lease() {
    let h = harness();
    assert!(!h.housekeeping.run_once().await.unwrap());
    h.repository.with(|state| {
        state.job_due = true;
        state.deleted_deliveries = 2;
    });
    h.steps.orphans.lock().unwrap().push(Orphan {
        monitor_id: "m_1".into(),
        firing_id: "f_9".into(),
    });
    let (logs, _guard) = Capture::install();
    assert!(h.housekeeping.run_once().await.unwrap());
    assert_eq!(
        h.repository.with(|state| state.claimed_jobs.clone()),
        vec!["cleanup_stale_firings_evaluator_rust"; 2]
    );
    assert_eq!(h.steps.calls.lock().unwrap().len(), 4);
    assert_eq!(
        h.repository
            .with(|state| (state.job_finished, state.job_holder.is_none())),
        (1, true)
    );
    let enqueued = h.repository.with(|state| state.enqueued.clone());
    assert_eq!(enqueued.len(), 1);
    assert_eq!(enqueued[0].1[0].action, "DISPATCH_RESOLVED");
    assert_eq!(
        h.handed.lock().unwrap()[0],
        ("alpha".to_string(), vec!["d_f_9".to_string()])
    );
    assert_eq!(
        logs.starting("monitor_evaluator.cleanup_done"),
vec!["monitor_evaluator.cleanup_done {'stale_pending_closed': 1, 'notifications_deleted': 1, 'firings_deleted': 1, \
              'orphaned_all_clears_enqueued': 1, 'deliveries_deleted': 2}"]
    );
    assert!(h.housekeeping.held().is_none());
}

#[tokio::test]
async fn a_failed_step_is_logged_and_the_rest_of_the_job_runs() {
    let h = harness();
    h.repository.with(|state| state.job_due = true);
    h.steps
        .failing
        .lock()
        .unwrap()
        .insert("delete_old_firings".to_string());
    let (logs, _guard) = Capture::install();
    assert!(h.housekeeping.run_once().await.unwrap());
    assert_eq!(
        logs.starting("monitor_evaluator.cleanup_step_failed"),
        vec!["monitor_evaluator.cleanup_step_failed context=alpha step=firings_deleted",]
    );
    assert_eq!(h.repository.with(|state| state.job_finished), 1);
}

#[tokio::test]
async fn a_run_cut_short_by_shutdown_releases_the_jobs_lease_and_its_renewals_stop() {
    let h = harness();
    h.repository.with(|state| state.job_due = true);
    let hold = Arc::new(Event::new());
    *h.steps.hold.lock().unwrap() = Some(hold.clone());
    let run = tokio::spawn({
        let housekeeping = h.housekeeping.clone();
        async move { housekeeping.run_once().await }
    });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(h.housekeeping.held().is_some());
    assert!(h.repository.with(|state| state.job_renewals) > 0);
    run.abort();
    assert!(run.await.is_err());
    let renewals = h.repository.with(|state| state.job_renewals);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(h.repository.with(|state| state.job_renewals), renewals);
    h.housekeeping.release_held().await;
    assert_eq!(
        h.repository
            .with(|state| (state.job_released, state.job_holder.is_none())),
        (1, true)
    );
    h.housekeeping.release_held().await;
    assert_eq!(h.repository.with(|state| state.job_released), 1);
}
