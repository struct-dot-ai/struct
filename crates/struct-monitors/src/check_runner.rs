//! Run one check from claim through final write-back. Set the horizon, instrument
//! [`crate::monitor_activities::run_monitor_check`], hand off delivery rows and log commits.
//! Report any committed page or all-clear missing a required delivery row.

use std::sync::Arc;

use struct_ql::json::Json;
use struct_ql::{Parser, Timestamp};

use crate::caches::Caches;
use crate::host::Host;
use crate::model::{
    Firing, Monitor, TransitionResult, DELIVERY_ACTION_FIRING, DELIVERY_ACTION_REPEAT,
    DELIVERY_ACTION_RESOLVED, STATE_EVALUATION_ERROR,
};
use crate::monitor_activities::{
    run_monitor_check, CheckFailure, CheckRun, CheckRunKind, EvaluatorPolicy,
};
use crate::monitor_evaluation_service::{EvaluationService, Lifecycle};
use crate::monitor_evaluator_repository::{
    add_micros, micros_between, ClaimedCheck, DeliveryIntent, WriteBackOutcome,
};
use crate::monitor_health::is_unhealthy_episode;
use crate::monitor_utils::compute_fingerprint;
use crate::monitor_write_scope::{CheckWrites, CommittedTransition};
use crate::pyjson::{object, truthy};
use crate::reader::Reader;
use crate::signals::{self, Level, Signals};
use crate::store::{Fence, FinishCheck, MonitorStore, WriteBackResult};
use crate::words::Words;

/// Receivers that record a ledger row when they get a message (`mcp_only` records none).
pub const LEDGER_RECEIVERS: [&str; 4] = ["slack", "webhook", "email", "managed_monitors"];
/// Dispatch's default repeat interval.
pub const DEFAULT_REPEAT_INTERVAL_SECONDS: i64 = 14_400;

/// The numbers a check uses (`EvaluatorConfig`), and the pipeline this evaluator is.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckConfig {
    /// Pipeline label for this check, normally `evaluator_rust`.
    pub pipeline: String,
    pub lease_seconds: i64,
    pub catch_up_horizon_seconds: i64,
    pub write_back_budget_seconds: f64,
    pub held_query_budget_seconds: f64,
}

impl Default for CheckConfig {
    fn default() -> CheckConfig {
        CheckConfig {
            pipeline: "evaluator_rust".into(),
            lease_seconds: crate::monitor_evaluator_repository::LEASE_SECONDS,
            catch_up_horizon_seconds: crate::monitor_evaluator_repository::CATCH_UP_HORIZON_SECONDS,
            write_back_budget_seconds: 20.0,
            held_query_budget_seconds: 45.0,
        }
    }
}

/// `CheckOutcome`: what one claimed check ended as.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckOutcome {
    /// `completed`, `retry_scheduled`, `dropped`, `held`, `refused`, `lifecycle_refused`, `skipped` or
    /// `horizon_skipped`.
    pub outcome: String,
    pub write_back: Option<WriteBackResult>,
    /// The delivery rows handed to the delivery loop.
    pub delivery_ids: Vec<String>,
    /// The check evaluated its due point as of that time.
    pub as_of: bool,
    pub refusal: Option<String>,
    /// The commit lines' transitions, in order (also logged).
    pub committed: Vec<CommittedTransition>,
}

impl CheckOutcome {
    fn new(
        outcome: &str,
        write_back: Option<WriteBackResult>,
        refusal: Option<String>,
    ) -> CheckOutcome {
        CheckOutcome {
            outcome: outcome.into(),
            write_back,
            delivery_ids: Vec::new(),
            as_of: false,
            refusal,
            committed: Vec::new(),
        }
    }
}

/// `retry_pending`: a retry's failed point is newer than the last completed check.
pub fn retry_pending(
    retry_eval_at: Option<Timestamp>,
    last_evaluated_at: Option<Timestamp>,
) -> bool {
    match (retry_eval_at, last_evaluated_at) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(retry), Some(last)) => retry > last,
    }
}

/// `check_point`: a pending retry's failed point, else the due time.
pub fn check_point(claimed: &ClaimedCheck) -> Timestamp {
    match claimed.retry_eval_at {
        Some(retry) if retry_pending(Some(retry), claimed.last_evaluated_at) => retry,
        _ => claimed.due_at,
    }
}

/// `points_between`: whole cadences from `earlier` to `later`.
pub fn points_between(earlier: Timestamp, later: Timestamp, cadence_seconds: i64) -> i64 {
    let step = if cadence_seconds == 0 {
        60
    } else {
        cadence_seconds
    }
    .max(1) as f64;
    let seconds = micros_between(later, earlier) as f64 / 1_000_000.0;
    ((seconds / step + 1e-9).floor() as i64).max(0)
}

/// `int(x or default)` for a JSON value.
fn int_or(value: Option<&Json>, default: i64) -> i64 {
    match value.filter(|v| truthy(v)) {
        Some(Json::Int(i)) => i64::try_from(*i).unwrap_or(default),
        Some(Json::Float(f)) => f.trunc() as i64,
        Some(Json::Bool(true)) => 1,
        Some(Json::Str(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

/// `_repeat_terms`: (receivers that record a ledger row, the shortest repeat interval).
pub fn repeat_terms(monitor: &Monitor) -> (i64, i64) {
    let configs: Vec<&Json> = monitor
        .delivery_configs
        .as_array()
        .unwrap_or_default()
        .iter()
        .filter(|entry| {
            entry
                .get("type")
                .and_then(Json::as_str)
                .is_some_and(|t| LEDGER_RECEIVERS.contains(&t))
        })
        .collect();
    let groups = monitor
        .notification_group_ids
        .as_array()
        .map_or(0, <[Json]>::len);
    let mut intervals: Vec<i64> = configs
        .iter()
        .map(|entry| {
            int_or(
                entry.get("repeat_interval_seconds"),
                DEFAULT_REPEAT_INTERVAL_SECONDS,
            )
        })
        .collect();
    if groups > 0 {
        intervals.push(DEFAULT_REPEAT_INTERVAL_SECONDS);
    }
    let receivers = i64::try_from(configs.len() + groups).unwrap_or(i64::MAX);
    (
        receivers,
        intervals
            .into_iter()
            .min()
            .unwrap_or(DEFAULT_REPEAT_INTERVAL_SECONDS),
    )
}

fn once_per_receiver(firing: &Firing) -> bool {
    firing.detail("each_new_row").is_some_and(truthy) || is_unhealthy_episode(firing)
}

/// Offer deliveries still owed after the transition commits. Each intent gets a fresh ID from
/// `new_id`, even if the insert is refused.
pub fn offered_deliveries(
    monitor: &Monitor,
    transitions: &[TransitionResult],
    mut new_id: impl FnMut() -> String,
) -> Vec<DeliveryIntent> {
    let (receivers, interval) = repeat_terms(monitor);
    let mut intents = Vec::new();
    for t in transitions {
        let Some(firing) = &t.firing else { continue };
        let action = t.action.as_str();
        if ![
            DELIVERY_ACTION_FIRING,
            DELIVERY_ACTION_REPEAT,
            DELIVERY_ACTION_RESOLVED,
        ]
        .contains(&action)
        {
            continue;
        }
        let (repeat_receivers, repeat_interval_seconds) = if action == DELIVERY_ACTION_REPEAT {
            (
                Some(receivers),
                (!once_per_receiver(firing)).then_some(interval),
            )
        } else {
            (None, None)
        };
        intents.push(DeliveryIntent {
            id: new_id(),
            monitor_id: monitor.id.clone(),
            firing_id: firing.id.clone(),
            action: action.to_string(),
            repeat_receivers,
            repeat_interval_seconds,
        });
    }
    intents
}

/// `gap_marker`: a closed `evaluation_error` row saying which points a now-only check skipped.
pub fn gap_marker(
    monitor: &Monitor,
    first_skipped: Timestamp,
    points: i64,
    id: String,
    created: Timestamp,
) -> Firing {
    let cadence = monitor.cadence().max(1);
    let last_skipped = add_micros(
        first_skipped,
        i128::from(cadence) * i128::from(points - 1) * 1_000_000,
    );
    let message = format!(
        "{points} missed check{} from {} to {} could not be checked as of their own time, so this monitor was checked \
         only now. Condition and template monitors catch up missed checks; a stored raw_sql source cannot be \
         evaluated at past points.",
        if points != 1 { "s" } else { "" },
        first_skipped.isoformat(),
        last_skipped.isoformat()
    );
    Firing {
        id,
        owner: monitor.owner.clone(),
        monitor_id: monitor.id.clone(),
        state: STATE_EVALUATION_ERROR.into(),
        started_at: first_skipped,
        ended_at: Some(last_skipped),
        query_value: None,
        evaluation_details: object(vec![
            ("evaluation_error", Json::Str(message)),
            (
                "evaluation_gap",
                object(vec![
                    ("from", Json::Str(first_skipped.isoformat())),
                    ("to", Json::Str(last_skipped.isoformat())),
                    ("points", Json::Int(i128::from(points))),
                    ("reason", Json::Str("checked_now_only".into())),
                ]),
            ),
        ]),
        group_dimensions: Json::Object(Vec::new()),
        fingerprint: compute_fingerprint(&monitor.id, &monitor.labels(), None),
        created_at: created,
        updated_at: created,
    }
}

/// `CheckRunner`: runs one claimed check end to end.
pub struct CheckRunner<'a, S, R, H, G> {
    pub store: &'a S,
    pub reader: &'a R,
    pub host: &'a crate::Bound<'a, H>,
    pub signals: &'a G,
    pub parser: Arc<dyn Parser>,
    /// The process's caches (one per evaluator process, shared by its checks).
    pub caches: &'a Caches,
    pub config: CheckConfig,
}

impl<'a, S, R, H, G> CheckRunner<'a, S, R, H, G>
where
    S: MonitorStore,
    R: Reader,
    H: Host,
    G: Signals,
{
    fn count(&self, metric: &str, owner_str: &str, extra: &[(&str, &str)], value: f64) {
        let mut attrs = vec![(crate::signal_names::CONTEXT_KEY, owner_str)];
        attrs.extend_from_slice(extra);
        self.signals.count(metric, &attrs, value);
    }

    fn fence(&self, claimed: &ClaimedCheck) -> Fence {
        Fence {
            monitor_id: claimed.monitor_id.clone(),
            token: claimed.lease_token.clone(),
            pipeline: self.config.pipeline.clone(),
        }
    }

    async fn finish_check(
        &self,
        claimed: &ClaimedCheck,
        finish: FinishCheck,
    ) -> Result<WriteBackResult, CheckFailure> {
        self.store
            .finish_check(&self.fence(claimed), &finish)
            .await
            .map_err(|e| CheckFailure::Store(format!("{e:?}")))
    }

    /// One check. A database error is `Err` (the evaluator leaves the lease to run out); every
    /// other ending is a [`CheckOutcome`]. `hand_over` gets the delivery rows written, once, before
    /// the commit lines are logged.
    pub async fn run(
        &self,
        owner_str: &str,
        claimed: &ClaimedCheck,
        lease_alive: &(dyn Fn() -> bool + Sync),
        hold_seconds: Option<f64>,
        poll_error: Option<String>,
        hand_over: &(dyn Fn(&str, &[String]) + Sync),
    ) -> Result<CheckOutcome, CheckFailure> {
        self.count_claim(owner_str, claimed);
        let point = check_point(claimed);
        let horizon = add_micros(
            self.host.now(),
            -i128::from(self.config.catch_up_horizon_seconds) * 1_000_000,
        );
        if point < horizon {
            return self.skip_to_horizon(owner_str, claimed, point).await;
        }
        let mut svc = EvaluationService {
            store: self.store,
            reader: self.reader,
            host: self.host,
            signals: self.signals,
            parser: Arc::clone(&self.parser),
            caches: self.caches,
            owner_key: owner_str.to_string(),
            writes: CheckWrites::new(self.fence(claimed)),
            lifecycle: Lifecycle::default(),
        };
        let mut policy =
            EvaluatorPolicy::new(claimed, lease_alive, poll_error.clone(), &self.config);
        if claimed.poll_overdue {
            self.signals.log(
                Level::Warning,
                &format!(
                    "monitor_evaluator.check_poll_overdue{} monitor_id={} due_at={}: the cloud metric \
                     poll never read this point; recording a failed check: {}",
                    self.signals.words().field(&owner_str),
                    claimed.monitor_id,
                    claimed.due_at.isoformat(),
                    poll_error.as_deref().unwrap_or("None")
                ),
            );
        }
        let evaluation_id = format!("evaluator-{}", self.host.new_uuid());
        let ran = run_monitor_check(&mut svc, &mut policy, &evaluation_id).await;
        let result = match ran {
            Ok(run) => {
                self.after(owner_str, claimed, run, &policy, &svc.writes, hand_over)
                    .await
            }
            Err(failure) => Err(failure),
        };
        if !svc.writes.committed.is_empty() {
            self.log_committed(owner_str, claimed, &svc.writes.committed, hold_seconds);
        }
        if !svc.writes.owed_missing.is_empty() {
            self.log_owed_missing(owner_str, claimed, &svc.writes.owed_missing);
        }
        result.map(|mut outcome| {
            outcome.committed = svc.writes.committed.clone();
            outcome
        })
    }

    async fn after(
        &self,
        owner_str: &str,
        claimed: &ClaimedCheck,
        run: CheckRun,
        policy: &EvaluatorPolicy<'_>,
        writes: &CheckWrites,
        hand_over: &(dyn Fn(&str, &[String]) + Sync),
    ) -> Result<CheckOutcome, CheckFailure> {
        let mut outcome = match &run.kind {
            CheckRunKind::Held(error) => {
                let late = micros_between(self.host.now(), claimed.due_at) as f64 / 1_000_000.0;
                self.signals.log(
                    Level::Warning,
                    &format!(
                        "monitor_evaluator.check_held{} monitor_id={} due_at={} late={late:.0}s \
                         refusals={}: ClickHouse refused its query for capacity ({}); releasing the lease with the due \
                         point unchanged",
                        self.signals.words().field(&owner_str),
                        claimed.monitor_id,
                        claimed.due_at.isoformat(),
                        policy.held_queries,
                        crate::monitor_evaluation_service::truncate(error, 200)
                    ),
                );
                self.release(claimed).await?;
                self.count(
                    signals::MONITOR_EVALUATOR_CHECKS_TOTAL,
                    owner_str,
                    &[("outcome", "held")],
                    1.0,
                );
                return Ok(CheckOutcome::new("held", None, None));
            }
            CheckRunKind::Busy => {
                self.signals.log(
                    Level::Warning,
                    &format!(
                        "monitor_evaluator.write_guard_busy{} monitor_id={}: the write guard stayed \
                         busy for {:.0}s; releasing the lease",
                        self.signals.words().field(&owner_str),
                        claimed.monitor_id, self.config.write_back_budget_seconds
                    ),
                );
                self.release(claimed).await?;
                self.count(
                    signals::MONITOR_EVALUATOR_CHECKS_TOTAL,
                    owner_str,
                    &[("outcome", "dropped")],
                    1.0,
                );
                return Ok(CheckOutcome::new("dropped", None, None));
            }
            CheckRunKind::Completed | CheckRunKind::RetryScheduled | CheckRunKind::Dropped => {
                if let Some(refusal) = run.write_back.as_ref().and_then(|r| r.refusal) {
                    self.refused(owner_str, claimed, refusal.as_str())
                } else {
                    let kind = match run.kind {
                        CheckRunKind::Completed => "completed",
                        CheckRunKind::RetryScheduled => "retry_scheduled",
                        _ => "dropped",
                    };
                    if let (CheckRunKind::Completed, Some(result)) = (&run.kind, &run.write_back) {
                        self.count_skipped(owner_str, claimed, &run, result);
                    }
                    let mut outcome = self.finished(owner_str, kind, run.write_back.clone(), None);
                    outcome.as_of = run.evaluated_at.is_some();
                    outcome
                }
            }
            CheckRunKind::Refused(reason) => {
                let result = self
                    .finish_check(
                        claimed,
                        FinishCheck::bare(claimed.due_at, WriteBackOutcome::LifecycleRefused),
                    )
                    .await?;
                self.finished(
                    owner_str,
                    "lifecycle_refused",
                    Some(result),
                    Some(reason.clone()),
                )
            }
            CheckRunKind::Missing => {
                let result = self
                    .finish_check(
                        claimed,
                        FinishCheck::bare(claimed.due_at, WriteBackOutcome::Dropped),
                    )
                    .await?;
                self.finished(owner_str, "dropped", Some(result), None)
            }
            CheckRunKind::PipelineMoved => self.refused(owner_str, claimed, "pipeline_moved"),
            CheckRunKind::Fenced(refusal) => self.refused(owner_str, claimed, refusal.as_str()),
        };
        let mut delivery_ids = writes.delivery_ids.clone();
        if let Some(result) = &outcome.write_back {
            delivery_ids.extend(result.delivery_ids.iter().cloned());
        }
        if !delivery_ids.is_empty() {
            hand_over(owner_str, &delivery_ids);
            outcome.delivery_ids = delivery_ids;
        }
        Ok(outcome)
    }

    async fn release(&self, claimed: &ClaimedCheck) -> Result<bool, CheckFailure> {
        self.store
            .release(&claimed.monitor_id, &claimed.lease_token)
            .await
            .map_err(|e| CheckFailure::Store(format!("{e:?}")))
    }

    async fn skip_to_horizon(
        &self,
        owner_str: &str,
        claimed: &ClaimedCheck,
        point: Timestamp,
    ) -> Result<CheckOutcome, CheckFailure> {
        let mut finish = FinishCheck::bare(claimed.due_at, WriteBackOutcome::HorizonSkipped);
        finish.catch_up_horizon_seconds = Some(self.config.catch_up_horizon_seconds);
        let result = self.finish_check(claimed, finish).await?;
        if let Some(refusal) = result.refusal {
            return Ok(self.refused(owner_str, claimed, refusal.as_str()));
        }
        let skipped = result.next_eval_at.map_or(0, |next| {
            points_between(point, next, claimed.cadence_seconds.unwrap_or(60))
        });
        self.signals.log(
            Level::Warning,
            &format!(
                "monitor_evaluator.points_skipped{} monitor_id={} from={} next={} points={skipped} \
                 reason=older_than_24h",
                self.signals.words().field(&owner_str),
                claimed.monitor_id,
                point.isoformat(),
                result.next_eval_at.map_or_else(|| "None".to_string(), |n| n.isoformat())
            ),
        );
        self.count(
            signals::MONITOR_EVALUATOR_SKIPPED_POINTS_TOTAL,
            owner_str,
            &[("reason", "older_than_24h")],
            skipped as f64,
        );
        Ok(self.finished(owner_str, "horizon_skipped", Some(result), None))
    }

    fn count_skipped(
        &self,
        owner_str: &str,
        claimed: &ClaimedCheck,
        run: &CheckRun,
        result: &WriteBackResult,
    ) {
        let cadence = run
            .monitor
            .as_ref()
            .map(|m| m.cadence_seconds)
            .filter(|c| *c != 0)
            .or(claimed.cadence_seconds)
            .unwrap_or(60);
        if run.gap_points > 0 {
            if let Some(check) = &run.check {
                self.signals.log(
                    Level::Warning,
                    &format!(
                        "monitor_evaluator.points_skipped{} monitor_id={} from={} points={} \
                         reason=checked_now_only: it can't be evaluated as of a past time (a stored raw_sql source)",
                        self.signals.words().field(&owner_str),
                        claimed.monitor_id,
                        check.at.isoformat(),
                        run.gap_points
                    ),
                );
            }
            self.count(
                signals::MONITOR_EVALUATOR_SKIPPED_POINTS_TOTAL,
                owner_str,
                &[("reason", "checked_now_only")],
                run.gap_points as f64,
            );
        }
        if let (Some(_), Some(next), Some(check)) =
            (run.evaluated_at, result.next_eval_at, run.check)
        {
            let beyond = points_between(check.at, next, cadence) - 1;
            if beyond > 0 && next <= result.db_now.unwrap_or_else(|| self.host.now()) {
                self.count(
                    signals::MONITOR_EVALUATOR_SKIPPED_POINTS_TOTAL,
                    owner_str,
                    &[("reason", "older_than_24h")],
                    beyond as f64,
                );
            }
        }
    }

    fn count_claim(&self, owner_str: &str, claimed: &ClaimedCheck) {
        if claimed.lease_expired {
            self.count(
                signals::MONITOR_EVALUATOR_LEASE_EXPIRED_TOTAL,
                owner_str,
                &[],
                1.0,
            );
            self.signals.log(
                Level::Warning,
                &format!(
                    "monitor_evaluator.lease_expired{} monitor_id={} due_at={} attempts={}: its \
                     previous check's lease ran out unfinished; checking it now",
                    self.signals.words().field(&owner_str),
                    claimed.monitor_id,
                    claimed.due_at.isoformat(),
                    claimed.attempts
                ),
            );
        }
        let abandoned = (claimed.attempts - 1).max(0);
        if abandoned > 0 {
            self.count(
                signals::MONITOR_EVALUATOR_ABANDONED_CHECKS_TOTAL,
                owner_str,
                &[],
                1.0,
            );
        }
        if abandoned >= 3 {
            self.count(
                signals::MONITOR_EVALUATOR_ABANDONED_STREAK_TOTAL,
                owner_str,
                &[],
                1.0,
            );
            self.signals.log(
                Level::Error,
                &format!(
                    "monitor_evaluator.abandoned_streak{} monitor_id={} abandoned={abandoned}: its \
                     checks keep being abandoned; it is checked less often (rule 9 backoff) until one writes back",
                    self.signals.words().field(&owner_str),
                    claimed.monitor_id
                ),
            );
        }
    }

    fn refused(&self, owner_str: &str, claimed: &ClaimedCheck, reason: &str) -> CheckOutcome {
        self.count(
            signals::MONITOR_EVALUATOR_WRITEBACK_REFUSED_TOTAL,
            owner_str,
            &[("reason", reason)],
            1.0,
        );
        self.signals.log(
            Level::Warning,
            &format!(
                "monitor_evaluator.writeback_refused{} monitor_id={} reason={reason}: this replica \
                 writes nothing more for this check",
                self.signals.words().field(&owner_str),
                claimed.monitor_id
            ),
        );
        self.count(
            signals::MONITOR_EVALUATOR_CHECKS_TOTAL,
            owner_str,
            &[("outcome", "refused")],
            1.0,
        );
        CheckOutcome::new("refused", None, Some(reason.into()))
    }

    fn finished(
        &self,
        owner_str: &str,
        outcome: &str,
        result: Option<WriteBackResult>,
        refusal: Option<String>,
    ) -> CheckOutcome {
        if let Some(r) = result.as_ref().and_then(|r| r.refusal) {
            self.count(
                signals::MONITOR_EVALUATOR_WRITEBACK_REFUSED_TOTAL,
                owner_str,
                &[("reason", r.as_str())],
                1.0,
            );
            self.count(
                signals::MONITOR_EVALUATOR_CHECKS_TOTAL,
                owner_str,
                &[("outcome", "refused")],
                1.0,
            );
            return CheckOutcome::new("refused", result, Some(r.as_str().into()));
        }
        self.count(
            signals::MONITOR_EVALUATOR_CHECKS_TOTAL,
            owner_str,
            &[("outcome", outcome)],
            1.0,
        );
        CheckOutcome::new(outcome, result, refusal)
    }

    /// `_log_committed`: one line per committed page or all-clear.
    fn log_committed(
        &self,
        owner_str: &str,
        claimed: &ClaimedCheck,
        committed: &[CommittedTransition],
        hold_seconds: Option<f64>,
    ) {
        let point = check_point(claimed).isoformat();
        let claimed_at = add_micros(
            claimed.lease_until,
            -i128::from(self.config.lease_seconds) * 1_000_000,
        )
        .isoformat();
        let hold = hold_seconds.map_or_else(|| "none".to_string(), |h| format!("{h:.0}"));
        for t in committed {
            self.signals.log(
                Level::Info,
                &commit_line(
                    self.signals.words(),
                    owner_str,
                    &claimed.monitor_id,
                    t,
                    &point,
                    &claimed_at,
                    &hold,
                ),
            );
        }
    }

    /// The tripwire's alarm, after the commit lines and however the check ended: one
    /// ERROR line and one `monitor_evaluator_delivery_owed_missing_total` count per committed page or
    /// all-clear whose transaction owed its delivery row but wrote none
    /// ([`crate::monitor_write_scope::owed_missing`]).
    fn log_owed_missing(
        &self,
        owner_str: &str,
        claimed: &ClaimedCheck,
        missing: &[CommittedTransition],
    ) {
        let point = check_point(claimed).isoformat();
        for t in missing {
            self.signals.log(
                Level::Error,
                &format!(
                    "monitor_evaluator.delivery_owed_missing{} monitor_id={} firing={} action={} \
                     point={point}: a committed transition owes this message but its transaction wrote no delivery \
                     row",
                    self.signals.words().field(&owner_str),
                    claimed.monitor_id, t.firing_id, t.action
                ),
            );
            self.count(
                signals::MONITOR_EVALUATOR_DELIVERY_OWED_MISSING_TOTAL,
                owner_str,
                &[("action", t.action.as_str())],
                1.0,
            );
        }
    }
}

/// The `monitor_evaluator.transition_committed` line.
pub fn commit_line(
    words: Words,
    owner_str: &str,
    monitor_id: &str,
    t: &CommittedTransition,
    point: &str,
    claimed_at: &str,
    hold: &str,
) -> String {
    format!(
        "monitor_evaluator.transition_committed{} monitor_id={monitor_id} firing={} action={} \
         delivery={} point={point} claimed_at={claimed_at} hold_seconds={hold}",
        words.field(&owner_str),
        t.firing_id,
        t.action,
        t.delivery_id.as_deref().unwrap_or("none")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> Timestamp {
        Timestamp::parse_iso(text).unwrap()
    }

    fn claimed(due: &str, retry: Option<&str>, last: Option<&str>) -> ClaimedCheck {
        ClaimedCheck {
            monitor_id: "m".into(),
            due_at: t(due),
            retry_eval_at: retry.map(t),
            lease_token: "tok".into(),
            lease_until: t(due),
            attempts: 1,
            lease_expired: false,
            cadence_seconds: Some(300),
            last_evaluated_at: last.map(t),
            poll_overdue: false,
        }
    }

    #[test]
    fn a_claim_covers_its_due_point_or_its_pending_retry() {
        let due = "2026-10-02T12:15:00Z";
        assert_eq!(check_point(&claimed(due, None, None)), t(due));
        assert_eq!(
            check_point(&claimed(
                due,
                Some("2026-10-02T12:10:00Z"),
                Some("2026-10-02T12:05:00Z")
            )),
            t("2026-10-02T12:10:00Z")
        );
        // A spent retry (not newer than the last completed check) is an ordinary check.
        assert_eq!(
            check_point(&claimed(
                due,
                Some("2026-10-02T12:10:00Z"),
                Some("2026-10-02T12:10:00Z")
            )),
            t(due)
        );
    }

    #[test]
    fn points_between_counts_whole_cadences() {
        let a = t("2026-10-02T12:00:00Z");
        assert_eq!(points_between(a, t("2026-10-02T12:14:59Z"), 300), 2);
        assert_eq!(points_between(a, t("2026-10-02T12:15:00Z"), 300), 3);
        assert_eq!(points_between(a, t("2026-10-02T11:00:00Z"), 300), 0);
        assert_eq!(points_between(a, t("2026-10-02T12:01:00Z"), 0), 1);
    }
}
