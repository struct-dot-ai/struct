//! Run a scheduled monitor check at its due point. Handle capacity holds and lifecycle refusals,
//! then protect the write phase through final write-back with the write guard.

use struct_ql::Timestamp;

use crate::host::{DependencyBackoff, Host};
use crate::lifecycle_refusal::lifecycle_refusal;
use crate::model::{Monitor, TransitionResult, SOURCE_TYPE_CONDITION, SOURCE_TYPE_TEMPLATE};
use crate::monitor_check_retry::{is_capacity_refusal, ScheduledCheck, CHECK_RETRY_DELAY_SECONDS};
use crate::monitor_evaluation_outcomes::EvaluationObservation;
use crate::monitor_evaluation_service::{truncate, EvaluationService, Fail, Outcome};
use crate::monitor_evaluator_repository::{ClaimedCheck, WriteBackOutcome};
use crate::reader::Reader;
use crate::signals::{Level, Signals};
use crate::store::{
    CheckLifecycle, FenceRefusal, FinishCheck, GuardError, MonitorStore, PagePending, PageRead,
    WriteBackResult,
};

/// What one check did (`CheckRun`).
#[derive(Clone, Debug, PartialEq)]
pub enum CheckRunKind {
    /// The state machine ran.
    Completed,
    /// A first attempt failed on a transient error; its one retry is scheduled.
    RetryScheduled,
    /// The monitor was disabled, regrouped or redefined while its query ran.
    Dropped,
    /// The lifecycle refused (`signal_names::PAUSED`, `signal_names::UNAVAILABLE`).
    Refused(String),
    /// The monitor is gone.
    Missing,
    /// The switch no longer names this pipeline (the write guard refused).
    PipelineMoved,
    /// The fence refused a write.
    Fenced(FenceRefusal),
    /// ClickHouse refused the query for capacity through the whole hold (`MonitorQueryHeld`).
    Held(String),
    /// The write guard stayed busy for the whole write-back budget (`MonitorGroupingBusy`).
    Busy,
}

/// `CheckRun`.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckRun {
    pub kind: CheckRunKind,
    pub check: Option<ScheduledCheck>,
    pub evaluated_at: Option<Timestamp>,
    pub transitions: Vec<TransitionResult>,
    pub monitor: Option<Monitor>,
    pub observation: Option<EvaluationObservation>,
    /// The last write-back's result, when the write phase ran it.
    pub write_back: Option<WriteBackResult>,
    /// Points a now-only check skipped (the gap marker).
    pub gap_points: i64,
}

impl CheckRun {
    fn bare(kind: CheckRunKind) -> CheckRun {
        CheckRun {
            kind,
            check: None,
            evaluated_at: None,
            transitions: Vec::new(),
            monitor: None,
            observation: None,
            write_back: None,
            gap_points: 0,
        }
    }
}

/// An unhandled error leaves the lease to expire so another claim can retry the same point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckFailure {
    Store(String),
    Raised(String),
}

/// `EvaluatorCheckPolicy`'s state for one check.
pub struct EvaluatorPolicy<'p> {
    pub claimed: &'p ClaimedCheck,
    pub poll_error: Option<String>,
    pub lease_alive: &'p (dyn Fn() -> bool + Sync),
    pub catch_up_horizon_seconds: i64,
    pub write_back_budget_seconds: f64,
    pub held_query_budget_seconds: f64,
    pub pipeline: String,
    pub held_queries: u32,
    held_since: Option<f64>,
    hold_backoff: DependencyBackoff,
    write_started: Option<f64>,
}

impl<'p> EvaluatorPolicy<'p> {
    pub fn new(
        claimed: &'p ClaimedCheck,
        lease_alive: &'p (dyn Fn() -> bool + Sync),
        poll_error: Option<String>,
        config: &crate::check_runner::CheckConfig,
    ) -> EvaluatorPolicy<'p> {
        EvaluatorPolicy {
            claimed,
            poll_error,
            lease_alive,
            catch_up_horizon_seconds: config.catch_up_horizon_seconds,
            write_back_budget_seconds: config.write_back_budget_seconds,
            held_query_budget_seconds: config.held_query_budget_seconds,
            pipeline: config.pipeline.clone(),
            held_queries: 0,
            held_since: None,
            hold_backoff: DependencyBackoff::default(),
            write_started: None,
        }
    }

    /// `scheduled_check`: a pending retry repeats its failed point; else the due point.
    pub fn scheduled_check(&self, monitor: &Monitor) -> ScheduledCheck {
        if let Some(pending) = monitor.retry_eval_at {
            if crate::check_runner::retry_pending(Some(pending), monitor.last_evaluated_at) {
                return ScheduledCheck {
                    at: pending,
                    is_retry: true,
                    may_retry: false,
                };
            }
        }
        ScheduledCheck {
            at: self.claimed.due_at,
            is_retry: false,
            may_retry: monitor.cadence() > CHECK_RETRY_DELAY_SECONDS,
        }
    }

    /// `evaluated_at`: the check's point, unless a retry or a monitor only checkable now.
    pub fn evaluated_at(&self, monitor: &Monitor, check: &ScheduledCheck) -> Option<Timestamp> {
        if check.is_retry {
            return None;
        }
        can_evaluate_as_of(monitor).then_some(check.at)
    }

    /// `unable_to_check`: a `poll_overdue` claim's failed check.
    pub fn unable_to_check(&self, check: &ScheduledCheck) -> Option<String> {
        if !self.claimed.poll_overdue || check.is_retry {
            return None;
        }
        Some(
            self.poll_error
                .clone()
                .unwrap_or_else(|| poll_overdue_error(check.at)),
        )
    }

    /// `hold_query`: wait in this check's place and ask again, within the budget, while the lease lives.
    async fn hold_query<H: Host, G: Signals>(
        &mut self,
        host: &H,
        signals: &G,
        owner_str: &str,
    ) -> bool {
        let now = host.monotonic();
        let since = *self.held_since.get_or_insert(now);
        let delay = self.hold_backoff.failed(host.random());
        self.held_queries += 1;
        if now - since + delay > self.held_query_budget_seconds || !(self.lease_alive)() {
            return false;
        }
        signals.log(
            Level::Warning,
            &format!(
                "monitor_evaluator.query_held{} monitor_id={} due_at={} attempt={} retry_in={:.1}s: \
                 ClickHouse refused the check's query for capacity; it waits and asks again",
                signals.words().field(&owner_str),
                self.claimed.monitor_id,
                self.claimed.due_at.isoformat(),
                self.held_queries,
                delay
            ),
        );
        host.sleep(delay).await;
        true
    }

    /// `retry_busy_write`: try the write phase again while the lease and the budget last (counted
    /// from the first try's write slot), after 0.25 s outside the slot.
    async fn retry_busy_write<H: Host>(&mut self, host: &H) -> bool {
        let started = self.write_started.unwrap_or_else(|| host.monotonic());
        if host.monotonic() - started >= self.write_back_budget_seconds || !(self.lease_alive)() {
            return false;
        }
        host.sleep(0.25).await;
        true
    }
}

/// `MonitorEvaluationService.can_evaluate_as_of` (struct-ql's, by `source_type` alone).
pub fn can_evaluate_as_of(monitor: &Monitor) -> bool {
    struct_ql::monitor_conditions::can_evaluate_as_of(&monitor.source_type)
}

/// `poll_progress.poll_overdue_error(point, None)`.
pub fn poll_overdue_error(point: Timestamp) -> String {
    format!(
        "Struct has not read this monitor's cloud metrics for {}: the cloud metric poll has read nothing yet, and \
         it never reads further back than three hours. This check could not be evaluated. See the cloud \
         connection's metric polling status for the poll's error.",
        point.isoformat()
    )
}

/// Read the lifecycle again to decide whether to refuse the check.
async fn recheck_lifecycle<S: MonitorStore, G: Signals>(
    store: &S,
    signals: &G,
    owner_str: &str,
) -> Option<String> {
    let lifecycle = match store.check_lifecycle().await {
        Ok(lifecycle) => lifecycle,
        Err(error) => {
            signals.log_exception(
                Level::Error,
                &format!(
                    "Monitor lifecycle lookup failed{}; lifecycle unavailable",
                    signals.words().prose(owner_str)
                ),
                &crate::signals::exception(&store.driver_error_class(&error), error.text()),
            );
            CheckLifecycle::Unavailable
        }
    };
    lifecycle_refusal(lifecycle).map(str::to_string)
}

fn refused_evaluation<G: Signals>(
    signals: &G,
    owner_str: &str,
    monitor_id: &str,
    evaluation_id: &str,
    reason: &str,
) {
    signals.app_event(
        crate::signal_names::SKIPPED_EVENT,
        &[
            (crate::signal_names::CONTEXT_KEY, owner_str),
            ("monitor_id", monitor_id),
            ("evaluation_id", evaluation_id),
            ("reason", reason),
        ],
    );
}

/// Record evaluation failures as `Class: message` on the cost span. Fence refusals and pending
/// pages belong to the write phase.
fn raised(fail: &Fail) -> Option<String> {
    match fail {
        Fail::Store(error) => Some(format!("{}: {error}", fail.class_name())),
        Fail::Raised(text) => Some(text.clone()),
        Fail::Fenced(_) | Fail::PagePending(_) => None,
    }
}

fn failure(fail: Fail) -> Result<CheckRun, CheckFailure> {
    match fail {
        Fail::Store(e) => Err(CheckFailure::Store(e)),
        Fail::Raised(e) => Err(CheckFailure::Raised(e)),
        Fail::Fenced(r) => Ok(CheckRun::bare(CheckRunKind::Fenced(r))),
        // The write loop waits and tries again; it never ends a check.
        Fail::PagePending(pending) => Err(CheckFailure::Raised(format!(
            "PagePending: firing {}",
            pending.firing_id
        ))),
    }
}

/// How often a check waiting for a page asks whether it is still unattempted
/// or being sent.
pub const PAGE_POLL_SECONDS: f64 = 0.25;

/// The recovery the check was about to commit waits for its firing's page
/// (`pending`), unattempted or being sent ([`MonitorStore::page_pending`]). The check gave up that try
/// of its write phase before anything of the close was written, so it holds neither its write slot nor
/// the write guard while it waits; its lease goes on being renewed as any running check's. It asks again
/// every [`PAGE_POLL_SECONDS`], each read within what is left of the host's bound
/// ([`Host::page_wait_until`]) and none once it has passed, until the page is neither, the bound has
/// passed, a read runs out of time or fails, or the process ends the wait ([`Host::page_wait_cut`]).
/// Then the write phase is tried again, and its own read decides: it commits the close, says so once
/// past the bound, or fails the check if it fails itself (`EvaluationService::page_sent_before`). A
/// lease found lost ends the wait for good: the next try's fenced writes are refused, so the check
/// writes nothing.
async fn wait_for_page<S, R, H, G>(
    svc: &mut EvaluationService<'_, S, R, H, G>,
    policy: &EvaluatorPolicy<'_>,
    pending: &PagePending,
) where
    S: MonitorStore,
    R: Reader,
    H: Host,
    G: Signals,
{
    let now = svc.host.monotonic();
    svc.writes.page_wait_began.get_or_insert(now);
    let Some(until) = svc.host.page_wait_until() else {
        return;
    };
    let mut seen = pending.clone();
    loop {
        if !(policy.lease_alive)() {
            svc.writes.page_wait_over = true;
            return;
        }
        if svc.host.page_wait_cut(&svc.owner_key, &seen) {
            return;
        }
        let now = svc.host.monotonic();
        if now >= until {
            return;
        }
        svc.host.sleep((until - now).min(PAGE_POLL_SECONDS)).await;
        let budget = until - svc.host.monotonic();
        if budget <= 0.0 {
            return;
        }
        match svc.store.page_pending(&pending.firing_id, budget).await {
            Ok(PageRead::Pending(now_seen)) => {
                svc.writes.page_last_seen = Some(now_seen.clone());
                seen = now_seen;
            }
            // Neither any more, the bound came during the read, or the read failed: the next try's
            // read decides.
            Ok(PageRead::NotPending | PageRead::OutOfTime) | Err(_) => return,
        }
    }
}

/// `run_monitor_check(input, EvaluatorCheckPolicy)`.
pub async fn run_monitor_check<S, R, H, G>(
    svc: &mut EvaluationService<'_, S, R, H, G>,
    policy: &mut EvaluatorPolicy<'_>,
    evaluation_id: &str,
) -> Result<CheckRun, CheckFailure>
where
    S: MonitorStore,
    R: Reader,
    H: Host,
    G: Signals,
{
    let owner_str = svc.owner_key.clone();
    let monitor_id = policy.claimed.monitor_id.clone();
    if let Some(reason) = recheck_lifecycle(svc.store, svc.signals, &owner_str).await {
        refused_evaluation(svc.signals, &owner_str, &monitor_id, evaluation_id, &reason);
        return Ok(CheckRun::bare(CheckRunKind::Refused(reason)));
    }
    let monitor = match svc.store.get_monitor(&monitor_id).await {
        Ok(Some(m)) => m,
        Ok(None) => {
            svc.signals.log(
                Level::Info,
                &format!("Monitor {owner_str}/{monitor_id} not found at evaluation time (likely soft-deleted); skipping"),
            );
            return Ok(CheckRun::bare(CheckRunKind::Missing));
        }
        Err(e) => return Err(CheckFailure::Store(format!("{e:?}"))),
    };
    let check = policy.scheduled_check(&monitor);
    let evaluated_at = policy.evaluated_at(&monitor, &check);
    let outcome = match policy.unable_to_check(&check) {
        Some(error) => svc.unable_to_check(&monitor, &error, &check),
        None => loop {
            // `async with monitor_eval_cost(input.monitor_id)`: each evaluation's own cost scope, ended
            // before a held query waits.
            let cost = svc.reader.evaluation_cost(&monitor_id);
            let outcome = match svc.evaluate(&monitor, &check, evaluated_at).await {
                Ok(o) => o,
                Err(fail) => {
                    match raised(&fail) {
                        Some(error) => cost.raised(&error),
                        None => drop(cost),
                    }
                    return failure(fail);
                }
            };
            drop(cost);
            let Some(refused) = outcome.error().filter(|e| is_capacity_refusal(e)).cloned() else {
                break outcome;
            };
            if !policy.hold_query(svc.host, svc.signals, &owner_str).await {
                svc.signals.log(
                    Level::Warning,
                    &format!(
                        "monitor.query_held{} monitor_id={monitor_id} eval={evaluation_id}: ClickHouse \
                         refused the check's query for capacity; it wrote nothing and is checked again", svc.signals.words().field(&owner_str)
                    ),
                );
                let mut run = CheckRun::bare(CheckRunKind::Held(refused.text));
                run.check = Some(check);
                return Ok(run);
            }
        },
    };
    if let Some(reason) = recheck_lifecycle(svc.store, svc.signals, &owner_str).await {
        refused_evaluation(svc.signals, &owner_str, &monitor_id, evaluation_id, &reason);
        let mut run = CheckRun::bare(CheckRunKind::Refused(reason));
        run.check = Some(check);
        run.monitor = Some(monitor);
        return Ok(run);
    }
    // `while True: async with policy.write_slot(): return await _write_evaluation(...)`: each try of
    // the write phase holds the host's write slot from before the guard to after the guard's
    // transaction ended; whatever ends the try (a busy guard included) ends the slot first.
    loop {
        let slot = svc.host.write_slot().await;
        if policy.write_started.is_none() {
            policy.write_started = Some(svc.host.monotonic());
        }
        let guard = match svc.store.write_guard(&monitor_id, &policy.pipeline).await {
            Ok(guard) => guard,
            Err(error) => {
                drop(slot);
                match error {
                    GuardError::Busy => {
                        if policy.retry_busy_write(svc.host).await {
                            continue;
                        }
                        return Ok(CheckRun::bare(CheckRunKind::Busy));
                    }
                    GuardError::PipelineMoved(_) => {
                        refused_evaluation(
                            svc.signals,
                            &owner_str,
                            &monitor_id,
                            evaluation_id,
                            "monitor_pipeline_moved",
                        );
                        let mut run = CheckRun::bare(CheckRunKind::PipelineMoved);
                        run.check = Some(check);
                        run.monitor = Some(monitor);
                        return Ok(run);
                    }
                    GuardError::Database(e) => return Err(CheckFailure::Store(e)),
                }
            }
        };
        let written = write_evaluation(
            svc,
            policy,
            &monitor,
            &check,
            &outcome,
            evaluated_at,
            evaluation_id,
        )
        .await;
        // Commit the guard transaction on success or roll it back on failure before releasing the
        // write slot.
        match written {
            Ok(_) => svc.store.release_write_guard(guard).await,
            Err(_) => svc.store.abandon_write_guard(guard).await,
        }
        drop(slot);
        // A recovery's page is unattempted or being sent. Wait for it holding
        // nothing, then try the write phase again; the write-back budget counts from that try. The
        // owner may have been paused or set for deletion meanwhile: read its lifecycle again, as
        // after the query, and refuse the rest of the check if so. What earlier tries committed stays in
        // the check's writes, handed over and logged as any check's.
        if let Err(Fail::PagePending(pending)) = &written {
            wait_for_page(svc, policy, pending).await;
            policy.write_started = None;
            if let Some(reason) = recheck_lifecycle(svc.store, svc.signals, &owner_str).await {
                refused_evaluation(svc.signals, &owner_str, &monitor_id, evaluation_id, &reason);
                let mut run = CheckRun::bare(CheckRunKind::Refused(reason));
                run.check = Some(check);
                run.monitor = Some(monitor);
                return Ok(run);
            }
            continue;
        }
        return match written {
            Ok(run) => Ok(run),
            Err(fail) => {
                let mut run = failure(fail)?;
                run.check = Some(check);
                run.monitor = Some(monitor);
                Ok(run)
            }
        };
    }
}

/// `_write_evaluation`: every state write of the check, then the last write-back, under the guard.
async fn write_evaluation<S, R, H, G>(
    svc: &mut EvaluationService<'_, S, R, H, G>,
    policy: &mut EvaluatorPolicy<'_>,
    monitor: &Monitor,
    check: &ScheduledCheck,
    outcome: &Outcome,
    evaluated_at: Option<Timestamp>,
    evaluation_id: &str,
) -> Result<CheckRun, Fail>
where
    S: MonitorStore,
    R: Reader,
    H: Host,
    G: Signals,
{
    let owner_str = svc.owner_key.clone();
    let current = svc
        .store
        .get_monitor(&monitor.id)
        .await
        .map_err(|e| Fail::Store(format!("{e:?}")))?;
    let unchanged = current.as_ref().is_some_and(|c| {
        c.enabled
            && same_key_set(&c.group_keys(), &monitor.group_keys())
            && c.source_type == monitor.source_type
            && crate::pyjson::py_eq(&c.source_config, &monitor.source_config)
    });
    let mut run = CheckRun::bare(CheckRunKind::Completed);
    run.check = Some(*check);
    run.evaluated_at = evaluated_at;
    let Some(current) = current.filter(|_| unchanged) else {
        run.kind = CheckRunKind::Dropped;
        run.monitor = Some(monitor.clone());
        finish(svc, policy, &mut run).await?;
        return Ok(run);
    };
    if outcome.retry() {
        svc.signals.log(
            Level::Info,
            &format!(
                "monitor.check_retry_scheduled{} monitor_id={} check_at={} error={}",
                svc.signals.words().field(&owner_str),
                monitor.id,
                check.at.isoformat(),
                truncate(outcome.error().map_or("None", |e| e.text.as_str()), 200)
            ),
        );
        run.kind = CheckRunKind::RetryScheduled;
        run.monitor = Some(current);
        finish(svc, policy, &mut run).await?;
        return Ok(run);
    }
    let (now, silences_at) = transition_times(svc.host, monitor, check, evaluated_at);
    let mut observation = if monitor.evaluation_revision == current.evaluation_revision {
        outcome.observation().cloned()
    } else {
        None
    };
    // An each-new-row check's outcome is kept only while the stored cursor is still the one it
    // read: an overlapping check that moved it owns the outcome.
    if let (Some(_), Outcome::Plain(plain)) = (&observation, &outcome) {
        if let Some(batch) = &plain.new_rows {
            match svc.store.row_cursor(&monitor.id).await {
                Ok(cursor) if cursor == batch.read_cursor => {}
                Ok(_) => observation = None,
                Err(error) => {
                    observation = None;
                    svc.signals.log(
                        Level::Warning,
                        &format!(
                            "monitor.outcome_cursor_unavailable{} monitor={} error={}",
                            svc.signals.words().field(&svc.owner_key),
                            monitor.id,
                            svc.store.driver_error_class(&error)
                        ),
                    );
                }
            }
        }
    }
    let transitions = match outcome {
        Outcome::Grouped(grouped) => {
            svc.transition_state_grouped(&current, grouped, now, silences_at, evaluation_id)
                .await?
        }
        Outcome::Plain(plain) => {
            svc.transition_state(&current, plain, now, silences_at, evaluation_id)
                .await?
        }
    };
    run.transitions = transitions;
    run.monitor = Some(current);
    run.observation = observation;
    finish(svc, policy, &mut run).await?;
    Ok(run)
}

fn same_key_set(a: &[String], b: &[String]) -> bool {
    let mut a: Vec<&String> = a.iter().collect();
    let mut b: Vec<&String> = b.iter().collect();
    a.sort();
    a.dedup();
    b.sort();
    b.dedup();
    a == b
}

/// `transition_times`: `(now, silences_at)` for the state machine.
fn transition_times<H: Host>(
    host: &H,
    monitor: &Monitor,
    check: &ScheduledCheck,
    evaluated_at: Option<Timestamp>,
) -> (Timestamp, Timestamp) {
    if check.is_retry {
        let decided_at = host.retry_now();
        return (
            check
                .transition_at(&monitor.source_type)
                .unwrap_or(decided_at),
            decided_at,
        );
    }
    match evaluated_at {
        Some(at) => (at, host.now()),
        None => {
            let now = host.wall_now();
            (now, now)
        }
    }
}

/// `EvaluatorCheckPolicy.finish`: the last write-back, inside the guard.
async fn finish<S, R, H, G>(
    svc: &mut EvaluationService<'_, S, R, H, G>,
    policy: &mut EvaluatorPolicy<'_>,
    run: &mut CheckRun,
) -> Result<(), Fail>
where
    S: MonitorStore,
    R: Reader,
    H: Host,
    G: Signals,
{
    let claimed = policy.claimed;
    let fence = svc.writes.fence.clone();
    let finish = match run.kind {
        CheckRunKind::Dropped => FinishCheck::bare(claimed.due_at, WriteBackOutcome::Dropped),
        CheckRunKind::RetryScheduled => {
            let mut f = FinishCheck::bare(claimed.due_at, WriteBackOutcome::RetryScheduled);
            f.check_at = run.check.map(|c| c.at);
            f.retry_delay_seconds = Some(CHECK_RETRY_DELAY_SECONDS);
            f
        }
        _ => {
            let Some(check) = run.check else {
                return Err(Fail::Raised(
                    "a completed check without its scheduled check".into(),
                ));
            };
            let monitor = run
                .monitor
                .clone()
                .ok_or_else(|| Fail::Raised("no monitor".into()))?;
            let stamped_at_point = run.evaluated_at.is_some()
                || (check.is_retry
                    && (monitor.source_type == SOURCE_TYPE_CONDITION
                        || monitor.source_type == SOURCE_TYPE_TEMPLATE));
            let completed_at = svc.host.now();
            let mut extra_rows = Vec::new();
            if !stamped_at_point && !check.is_retry {
                run.gap_points = crate::check_runner::points_between(
                    check.at,
                    completed_at,
                    monitor.cadence_seconds,
                );
                if run.gap_points > 0 {
                    extra_rows.push(crate::check_runner::gap_marker(
                        &monitor,
                        check.at,
                        run.gap_points,
                        svc.host.new_uuid(),
                        svc.host.wall_now(),
                    ));
                }
            }
            let mut f = FinishCheck::bare(
                claimed.due_at,
                if check.is_retry {
                    WriteBackOutcome::CompletedRetry
                } else {
                    WriteBackOutcome::Completed
                },
            );
            f.evaluated_at = Some(completed_at);
            f.catch_up_horizon_seconds =
                stamped_at_point.then_some(policy.catch_up_horizon_seconds);
            f.intents = crate::check_runner::offered_deliveries(&monitor, &run.transitions, || {
                svc.host.new_uuid()
            });
            f.extra_rows = extra_rows;
            f.check_at = Some(check.at);
            f.observation = run.observation.clone();
            f.evaluation_revision = monitor.evaluation_revision.clone();
            f
        }
    };
    let result = svc
        .store
        .finish_check(&fence, &finish)
        .await
        .map_err(|e| Fail::Store(format!("{e:?}")))?;
    if let Some(class) = &result.outcome_write_failed {
        svc.signals.log(
            Level::Warning,
            &format!(
                "monitor.outcome_write_failed{} monitor={} error={class}",
                svc.signals.words().field(&svc.owner_key),
                claimed.monitor_id
            ),
        );
    }
    run.write_back = Some(result);
    Ok(())
}
