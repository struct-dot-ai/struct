use std::sync::Mutex;

use chrono::{TimeZone, Utc};
use futures::future::BoxFuture;

use super::*;
use crate::clock::ManualClock;
use crate::fakes::logs::Capture;

#[derive(Default)]
struct Heartbeats {
    others: Mutex<Option<usize>>,
    reads: Mutex<usize>,
    lease: Arc<Mutex<Option<String>>>,
}

impl Heartbeats {
    fn set(&self, others: Option<usize>) {
        *self.others.lock().unwrap() = others;
    }
}

impl HeartbeatStore for Heartbeats {
    fn record(&self, _replica: String, _claims_ok: bool) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn others_healthy(&self, _replica: String) -> BoxFuture<'_, Option<usize>> {
        *self.reads.lock().unwrap() += 1;
        let others = *self.others.lock().unwrap();
        Box::pin(async move { others })
    }

    fn restart_lease_held(&self) -> BoxFuture<'_, Option<bool>> {
        let held = self.lease.lock().unwrap().is_some();
        Box::pin(async move { Some(held) })
    }

    fn take_restart_lease(&self, replica: String, seconds: u64) -> BoxFuture<'_, Option<bool>> {
        assert_eq!(seconds, RESTART_LEASE_SECONDS);
        let mut lease = self.lease.lock().unwrap();
        let taken = lease.is_none();
        if taken {
            *lease = Some(replica);
        }
        Box::pin(async move { Some(taken) })
    }
}

fn guard(heartbeats: &Arc<Heartbeats>) -> (ParserMemoryGuard, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0)
            .single()
            .unwrap(),
    ));
    let store: Arc<dyn HeartbeatStore> = heartbeats.clone();
    (
        ParserMemoryGuard::new(1_000, "evaluator-a".into(), Some(store), clock.clone()),
        clock,
    )
}

#[tokio::test]
async fn past_the_limit_with_another_healthy_replica_it_restarts_once() {
    let heartbeats = Arc::new(Heartbeats::default());
    heartbeats.set(Some(2));
    let (guard, _clock) = guard(&heartbeats);
    let (logs, _capture) = Capture::install();
    guard.check(1_000).await;
    assert!(!guard.restart().is_set());
    assert_eq!(*heartbeats.reads.lock().unwrap(), 0);
    guard.check(1_001).await;
    assert!(guard.restart().is_set());
    guard.check(5_000).await;
    let lines = logs.lines();
    let restarts: Vec<_> = lines
        .iter()
        .filter(|line| {
            line.message
                .starts_with("monitor_evaluator.parser_contexts_")
        })
        .collect();
    assert_eq!(restarts.len(), 1, "once per process");
    assert_eq!(restarts[0].level, tracing::Level::WARN);
    assert_eq!(
        restarts[0].message,
        "monitor_evaluator.parser_contexts_restart replica=evaluator-a contexts=1001 limit=1000 healthy_replicas=2: \
         shared parser prediction contexts passed the limit; draining as on SIGTERM and exiting 0 so \
         the platform starts a fresh process"
    );
    assert_eq!(*heartbeats.reads.lock().unwrap(), 1);
}

#[tokio::test]
async fn past_the_limit_alone_it_keeps_running_and_logs_an_error_once_an_hour() {
    let heartbeats = Arc::new(Heartbeats::default());
    heartbeats.set(Some(0));
    let (guard, clock) = guard(&heartbeats);
    let (logs, _capture) = Capture::install();
    guard.check(1_500).await;
    clock.advance(1_800.0);
    guard.check(1_600).await;
    heartbeats.set(None);
    clock.advance(1_800.0);
    guard.check(1_700).await;
    assert!(!guard.restart().is_set());
    let errors: Vec<_> = logs
        .lines()
        .into_iter()
        .filter(|line| {
            line.message
                .starts_with("monitor_evaluator.parser_contexts_over_limit")
        })
        .collect();
    assert_eq!(errors.len(), 2);
    assert!(errors
        .iter()
        .all(|line| line.level == tracing::Level::ERROR));
    assert_eq!(
        errors[0].message,
        "monitor_evaluator.parser_contexts_over_limit replica=evaluator-a contexts=1500 limit=1000: no other replica \
         reports a healthy heartbeat, so this replica keeps running instead of restarting; it restarts once another \
         is healthy"
    );
    assert!(errors[1]
        .message
        .contains("contexts=1700 limit=1000: the heartbeats or the restart lease can't be read"));
    heartbeats.set(Some(1));
    guard.check(1_800).await;
    assert!(guard.restart().is_set());
}

#[test]
fn another_replica_is_healthy_when_its_heartbeat_is_fresh_and_its_claims_work() {
    use crate::heartbeats::{healthy_others, heartbeat_value};
    let now = 1_764_612_000.0;
    let fields = vec![
        ("evaluator-a".to_string(), heartbeat_value(now, true)),
        ("evaluator-b".to_string(), heartbeat_value(now - 60.0, true)),
        ("evaluator-c".to_string(), heartbeat_value(now - 61.0, true)),
        ("evaluator-d".to_string(), heartbeat_value(now, false)),
        ("evaluator-e".to_string(), "not json".to_string()),
    ];
    assert_eq!(healthy_others(&fields, "evaluator-a", now), 1);
    assert_eq!(healthy_others(&fields, "evaluator-b", now), 1);
}

#[tokio::test]
async fn two_replicas_past_the_limit_together_restart_one_at_a_time() {
    let lease = Arc::new(Mutex::new(None));
    let store = |others: usize| {
        let heartbeats = Arc::new(Heartbeats {
            lease: lease.clone(),
            ..Heartbeats::default()
        });
        heartbeats.set(Some(others));
        heartbeats
    };
    let (a_store, b_store) = (store(1), store(1));
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0)
            .single()
            .unwrap(),
    ));
    let a = ParserMemoryGuard::new(
        1_000,
        "evaluator-a".into(),
        Some(a_store.clone()),
        clock.clone(),
    );
    let b = ParserMemoryGuard::new(
        1_000,
        "evaluator-b".into(),
        Some(b_store.clone()),
        clock.clone(),
    );
    let (logs, _capture) = Capture::install();
    tokio::join!(a.check(5_000), b.check(5_000));
    assert_eq!(
        [a.restart().is_set(), b.restart().is_set()]
            .iter()
            .filter(|set| **set)
            .count(),
        1,
        "exactly one replica restarts"
    );
    let (restarting, waiting) = if a.restart().is_set() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    let waiting_line: Vec<_> = logs
        .lines()
        .into_iter()
        .filter(|line| {
            line.message
                .starts_with("monitor_evaluator.parser_contexts_waiting")
        })
        .collect();
    assert_eq!(waiting_line.len(), 1);
    assert_eq!(waiting_line[0].level, tracing::Level::WARN);
    assert!(waiting_line[0].message.contains(
        "another replica holds the restart lease, so this one keeps running and restarts after it"
    ));
    let _ = restarting;
    *lease.lock().unwrap() = None;
    clock.advance(60.0);
    waiting.check(5_000).await;
    assert!(waiting.restart().is_set());
}

#[test]
fn a_draining_peer_is_not_counted_as_healthy() {
    use crate::heartbeats::{draining_value, healthy_others, heartbeat_value};
    let now = 1_764_612_000.0;
    let fields = vec![
        ("evaluator-b".to_string(), draining_value(now)),
        ("evaluator-c".to_string(), heartbeat_value(now, true)),
    ];
    assert_eq!(healthy_others(&fields, "evaluator-a", now), 1);
    assert_eq!(
        draining_value(now),
        "{\"at\": 1764612000.0, \"claims_ok\": false, \"draining\": true}"
    );
}

#[test]
fn only_the_holders_successor_frees_the_restart_lease() {
    use crate::heartbeats::{restart_lease_value, taken_by_predecessor};
    let taken_at = 1_764_611_000.0;
    let lease = restart_lease_value("evaluator-b-1", taken_at);
    assert!(
        taken_by_predecessor(&lease, "evaluator-b-1", taken_at + 60.0),
        "the holder's successor"
    );
    assert!(
        !taken_by_predecessor(&lease, "evaluator-c-1", taken_at + 60.0),
        "a newer process under another name"
    );
    assert!(
        !taken_by_predecessor(&lease, "evaluator-b-1", taken_at - 3_600.0),
        "the holder's own process"
    );
    assert!(!taken_by_predecessor(
        "not json",
        "evaluator-b-1",
        taken_at + 60.0
    ));
}

#[tokio::test]
async fn a_replica_whose_only_peer_is_restarting_waits_rather_than_calling_itself_alone() {
    let heartbeats = Arc::new(Heartbeats::default());
    heartbeats.set(Some(0));
    *heartbeats.lease.lock().unwrap() = Some("evaluator-b".to_string());
    let (guard, _clock) = guard(&heartbeats);
    let (logs, _capture) = Capture::install();
    guard.check(5_000).await;
    assert!(!guard.restart().is_set());
    let lines: Vec<_> = logs
        .lines()
        .into_iter()
        .filter(|line| {
            line.message
                .starts_with("monitor_evaluator.parser_contexts_")
        })
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].level, tracing::Level::WARN);
    assert!(lines[0].message.starts_with(
        "monitor_evaluator.parser_contexts_waiting replica=evaluator-a contexts=5000"
    ));
}
