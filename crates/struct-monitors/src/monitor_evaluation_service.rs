//! Evaluate monitor conditions and apply grouped or ungrouped transitions through the store.
//! [`decide`] contains the state machine decisions that require no I/O.

pub mod decide;

use std::sync::Arc;

use struct_ql::anomaly::AnomalyBand;
use struct_ql::errors::Fail as QlFail;
use struct_ql::interfaces::{RawRow, RowCursor};
use struct_ql::json::Json;
use struct_ql::{
    ConditionResult, EmptyCount, EvaluateOptions, GroupEvidence, Observations, Parser, Refusal,
    Timestamp,
};

use crate::caches::Caches;

use crate::host::Host;
use crate::model::*;
use crate::monitor_alert_facts::{facts_to_write, opening_details, FACTS_KEY};
use crate::monitor_cant_check::cant_check_cause;
use crate::monitor_check_retry::{is_capacity_refusal, CheckError, ScheduledCheck};
use crate::monitor_conditions::{
    condition_catalog, condition_source, ingested_at_not_ready, load_encodings, text_checks,
    unsupported_error, EncodingsUnavailable, Readiness, Source, TextChecks, UNSUPPORTED,
};
use crate::monitor_evaluation_outcomes::{observe_condition, EvaluationObservation};
use crate::monitor_health::{
    counts_as_failed_check, unhealthy_episode, unhealthy_error, COUNTED_CHECK_IDS_KEPT,
    EACH_NEW_ROW_HOLD_PREFIX, UNHEALTHY_AFTER_FAILED_CHECKS, UNHEALTHY_RESOLVED_REASON,
};
use crate::monitor_results::{finite_value, MAX_RESULT_GROUPS};
use crate::monitor_utils::compute_fingerprint;
use crate::monitor_write_scope::{pages, CheckWrites};
use crate::pyjson::{object, opt_str, py_str};
use crate::reader::{evaluate as run_language, Evaluated, Reader};
use crate::signals::{self, Level, Signals};
use crate::store::{
    FenceRefusal, MonitorStore, Owed, PagePending, PageRead, RowBatch, StoreError, StoreResult,
};

use decide::*;

/// `_UNDELIVERED_BATCH_SECONDS`: a batch nothing could take for this long closes as undelivered.
pub const UNDELIVERED_BATCH_SECONDS: f64 = 24.0 * 3600.0;
/// `_MAX_OPEN_ROW_BATCHES`: at most this many batches stay open per monitor.
pub const MAX_OPEN_ROW_BATCHES: usize = 10;

/// The reconciler's bounds (`_RECONCILE_*`).
pub const RECONCILE_GRACE_SECONDS: i64 = 300;
pub const RECONCILE_LOOKBACK_SECONDS: i64 = 86_400;
pub const RECONCILE_MAX_PER_TICK: usize = 20;

/// The budget of the one page read a recovery makes when its check reaches it
/// past the page wait's bound, the page never read (`EvaluationService::page_sent_before`). A grouped
/// check's reads past the bound share it.
pub const PAST_BOUND_PAGE_READ_SECONDS: f64 = 1.0;

/// Reasons a check step can stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    /// `MonitorCheckFenced`: the fence refused a write.
    Fenced(FenceRefusal),
    /// A database error fails the check and leaves the lease to expire.
    Store(String),
    /// A malformed stored value or another unexpected evaluation error.
    Raised(String),
    /// The check is about to commit a recovery that closes this page's firing,
    /// and the page is unattempted or being sent. The write phase's try is given up before that commit;
    /// `run_monitor_check` waits outside it and tries again ([`EvaluationService::page_sent_before`]).
    PagePending(PagePending),
}

impl Fail {
    /// `type(exc).__name__` for the best-effort logs.
    pub fn class_name(&self) -> &str {
        match self {
            Fail::Fenced(_) => "MonitorCheckFenced",
            Fail::Store(_) => "SQLAlchemyError",
            Fail::Raised(text) => text.split(':').next().unwrap_or("Exception"),
            Fail::PagePending(_) => "PagePending",
        }
    }
}

/// `EvaluationResult`: an ungrouped check.
#[derive(Clone, Debug, PartialEq)]
pub struct PlainResult {
    pub value: Option<f64>,
    pub breached: bool,
    pub no_data: bool,
    pub error: Option<CheckError>,
    pub retry: bool,
    pub evidence: Option<GroupEvidence>,
    pub observation: Option<EvaluationObservation>,
    pub duration_ms: i64,
    /// Each new row (`new_rows`, `row_cursor`, `read_cursor`); None for every other monitor.
    pub new_rows: Option<Box<NewRowBatch>>,
}

/// An each-new-row check's rows, the cursor to store with them, and the cursor it read (the
/// compare-and-set's expected value; None on a first check).
#[derive(Clone, Debug, PartialEq)]
pub struct NewRowBatch {
    pub rows: Vec<RawRow>,
    pub cursor: Option<RowCursor>,
    pub read_cursor: Option<RowCursor>,
    /// What the batch's firing keeps about its rows (`_new_rows_details`), made with the outcome when
    /// the check breached on rows; None otherwise.
    pub details: Option<Json>,
}

/// `_run_condition_reading`'s four values.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub result: Option<ConditionResult>,
    pub error: Option<CheckError>,
    pub duration_ms: i64,
    pub read_cursor: Option<RowCursor>,
}

impl Reading {
    fn failed(error: CheckError, duration_ms: i64) -> Reading {
        Reading {
            result: None,
            error: Some(error),
            duration_ms,
            read_cursor: None,
        }
    }
}

/// Why an attempt of the language has no result.
#[derive(Clone, Debug, PartialEq)]
enum NoResult {
    /// The evaluation's `ConditionError` message.
    Condition(String),
    /// What this build can't run: the check fails, saying what it is.
    Unsupported(Refusal),
}

/// An attempt's result and the class of the read that failed it, or why it has none.
type Attempted = Result<(ConditionResult, Option<crate::reader::ReadErrorClass>), NoResult>;

/// `GroupEvaluationResult`.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupResult {
    pub dimensions: Vec<(String, String)>,
    pub value: Option<f64>,
    pub breached: bool,
    pub missing: bool,
    pub evidence: Option<GroupEvidence>,
}

impl GroupResult {
    pub fn dimensions_json(&self) -> Json {
        Json::Object(
            self.dimensions
                .iter()
                .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
                .collect(),
        )
    }
}

/// `GroupedEvaluationOutcome`.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupedOutcome {
    pub groups: Vec<GroupResult>,
    pub error: Option<CheckError>,
    pub no_data: bool,
    pub empty_result: bool,
    pub silence_breaches: Option<bool>,
    pub retry: bool,
    pub observation: Option<EvaluationObservation>,
    pub duration_ms: i64,
}

/// What `evaluate` or `evaluate_grouped` returned.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Plain(PlainResult),
    Grouped(GroupedOutcome),
}

impl Outcome {
    pub fn error(&self) -> Option<&CheckError> {
        match self {
            Outcome::Plain(r) => r.error.as_ref(),
            Outcome::Grouped(g) => g.error.as_ref(),
        }
    }
    pub fn retry(&self) -> bool {
        match self {
            Outcome::Plain(r) => r.retry,
            Outcome::Grouped(g) => g.retry,
        }
    }
    pub fn observation(&self) -> Option<&EvaluationObservation> {
        match self {
            Outcome::Plain(r) => r.observation.as_ref(),
            Outcome::Grouped(g) => g.observation.as_ref(),
        }
    }
    fn no_data(&self) -> bool {
        match self {
            Outcome::Plain(r) => r.no_data,
            Outcome::Grouped(g) => g.no_data,
        }
    }
    fn duration_ms(&self) -> i64 {
        match self {
            Outcome::Plain(r) => r.duration_ms,
            Outcome::Grouped(g) => g.duration_ms,
        }
    }
    fn set_retry(&mut self) {
        match self {
            Outcome::Plain(r) => r.retry = true,
            Outcome::Grouped(g) => g.retry = true,
        }
    }

    /// A failed check, as `evaluate` returns one for a query that failed with `error`.
    pub fn failed(grouped: bool, error: CheckError, duration_ms: i64) -> Outcome {
        if grouped {
            Outcome::Grouped(GroupedOutcome {
                groups: Vec::new(),
                error: Some(error),
                no_data: false,
                empty_result: false,
                silence_breaches: None,
                retry: false,
                observation: Some(EvaluationObservation::error()),
                duration_ms,
            })
        } else {
            Outcome::Plain(PlainResult {
                value: None,
                breached: false,
                no_data: false,
                error: Some(error),
                retry: false,
                evidence: None,
                observation: Some(EvaluationObservation::error()),
                duration_ms,
                new_rows: None,
            })
        }
    }
}

/// The members of each named set at this check (`resolve_named_set`), as the host answers them; a set
/// the host can't answer is left out, and a condition reading it is refused.
fn named_sets<H: Host>(
    host: &H,
    owner_str: &str,
) -> std::collections::HashMap<String, Vec<String>> {
    let mut named_sets = std::collections::HashMap::new();
    for name in struct_ql::compile::runner::NAMED_SETS {
        if let Some(members) = host.named_set(name, owner_str) {
            named_sets.insert(name.to_string(), members);
        }
    }
    named_sets
}

/// `evaluate_condition`'s options for one attempt of the language; it reads in the check's scope
/// ([`crate::monitor_conditions::read_scope`]).
fn attempt_options(
    named_sets: std::collections::HashMap<String, Vec<String>>,
    cached_metric_types: Option<Vec<(String, struct_ql::compile::runner::LookedUpType)>>,
    observations: Observations,
    cursor: Option<RowCursor>,
    bands: Option<Vec<AnomalyBand>>,
    routing: struct_ql::rollups::Routing,
) -> EvaluateOptions {
    EvaluateOptions {
        empty_count: EmptyCount::Zero,
        cached_metric_types,
        named_sets,
        observations,
        cursor,
        bands,
        rollups: Some(routing),
        ..EvaluateOptions::default()
    }
}

/// Check for unsupported features at save time, before the first read. [`unsupported_error`]
/// describes a refusal to the author. Decode the source, validate its text, check the condition
/// and start evaluation with the host clock and named sets. Refuse dates outside the timeline.
/// Use an empty rollup catalog, no bands or cursor and no Observation encodings. The scheduled
/// check handles anything requiring reads. A compilation error or decoding failure alone is not
/// an unsupported feature.
///
/// The check reads as its build binds checks (`save_binding`): in the scope its host chooses, or, in a
/// standalone build, bound to the scope its host reports ([`Host::read_scope`]), read once. There,
/// give it a binding (`Installed`), which reports the scope it was bound to, or the API server's own
/// host, whose scope is its telemetry reader's, or none when the server has no reader: such a server
/// has no scope to bind, so this answers none there, and its save refuses nothing for this. A host
/// whose none means anything else (an evaluator's without a configured scope) would skip the check.
pub fn not_ported_before_reading<H: Host>(
    monitor: &Monitor,
    parser: &Arc<dyn Parser>,
    host: &H,
) -> Option<Refusal> {
    crate::save_binding::bound(host, monitor.owner.effective(), |host| {
        refused_before_reading(monitor, parser, host)
    })
}

/// [`not_ported_before_reading`] with its host bound as its build binds checks.
fn refused_before_reading<H: Host>(
    monitor: &Monitor,
    parser: &Arc<dyn Parser>,
    host: &crate::Bound<'_, H>,
) -> Option<Refusal> {
    let doc = match condition_source(monitor) {
        Source::DoesNotCompile(_) | Source::Raised(_) => return None,
        Source::Condition(doc) => *doc,
    };
    match text_checks(&doc, &**parser) {
        TextChecks::Pass => {}
        TextChecks::DoesNotCompile(_) => return None,
        TextChecks::Unsupported(refusal) => return Some(refusal),
    }
    match struct_ql::evaluate::check_condition(&doc, &**parser) {
        Ok(()) => {}
        Err(QlFail::Refused(refusal)) => return Some(refusal),
        Err(_) => return None,
    }
    let observations = if struct_ql::evaluate::reads_encodings(&doc) {
        Observations::Catalog(Arc::new(
            struct_ql::compile::observation::ObservationCatalog::empty(),
        ))
    } else {
        Observations::NoSource
    };
    let options = attempt_options(
        named_sets(host, monitor.owner.effective()),
        Some(Vec::new()),
        observations,
        None,
        None,
        struct_ql::rollups::Routing {
            catalog: Vec::new(),
            now: host.wall_now(),
        },
    );
    let t = struct_ql::monitor_conditions::condition_check_time(&doc, host.now());
    let mut evaluation = struct_ql::Evaluation::new(
        doc,
        t,
        crate::monitor_conditions::read_scope(host, monitor.owner.effective()),
        options,
        Arc::clone(parser),
    );
    match evaluation.start() {
        struct_ql::Step::Refused(Refusal::Condition(_)) => None,
        struct_ql::Step::Refused(refusal) => Some(refusal),
        struct_ql::Step::NeedRead(_) | struct_ql::Step::Done(_) => None,
    }
}

/// `_sanitise_clickhouse_error`: drop a trailing `(for url ...)` and `(version ...(...))`.
pub fn sanitise_clickhouse_error(message: &str) -> String {
    let cleaned = strip_url(message);
    let cleaned = strip_version(&cleaned);
    cleaned.trim().to_string()
}

fn trim_trailing_space(text: &str) -> &str {
    text.trim_end()
}

fn start_of_space_run(text: &str, at: usize) -> usize {
    let before = text.get(..at).unwrap_or("");
    let trimmed = before.trim_end();
    trimmed.len()
}

/// `\s*\(for url [^)]*\)\s*$`.
fn strip_url(text: &str) -> String {
    let body = trim_trailing_space(text);
    if !body.ends_with(')') {
        return text.to_string();
    }
    let close = body.len() - 1;
    let region_start = body
        .get(..close)
        .and_then(|b| b.rfind(')'))
        .map_or(0, |p| p + 1);
    let Some(region) = body.get(region_start..close) else {
        return text.to_string();
    };
    match region.find("(for url ") {
        Some(found) => {
            let start = start_of_space_run(text, region_start + found);
            text.get(..start).unwrap_or("").to_string()
        }
        None => text.to_string(),
    }
}

/// `\s*\(version [^(]*\([^)]*\)\)\s*$`.
fn strip_version(text: &str) -> String {
    let body = trim_trailing_space(text);
    if !body.ends_with("))") {
        return text.to_string();
    }
    let inner_close = body.len() - 2;
    let Some(inner_open) = body.get(..inner_close).and_then(|b| b.rfind('(')) else {
        return text.to_string();
    };
    if body
        .get(inner_open + 1..inner_close)
        .is_some_and(|s| s.contains(')'))
    {
        return text.to_string();
    }
    let Some(version_open) = body.get(..inner_open).and_then(|b| b.rfind('(')) else {
        return text.to_string();
    };
    if !body
        .get(version_open..)
        .is_some_and(|s| s.starts_with("(version "))
    {
        return text.to_string();
    }
    let start = start_of_space_run(text, version_open);
    text.get(..start).unwrap_or("").to_string()
}

/// `_condition_query_error`: a failed query's stored text; a ClickHouse timeout says so.
pub fn condition_query_error(message: &str) -> String {
    let cleaned = sanitise_clickhouse_error(message);
    if cleaned.contains("Code: 159") || cleaned.contains("TIMEOUT_EXCEEDED") {
        format!("The condition's query timed out: {cleaned}")
    } else {
        cleaned
    }
}

/// Silent group expiry is enabled by default for every owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lifecycle {
    pub expire_silent_groups: bool,
}

impl Default for Lifecycle {
    fn default() -> Lifecycle {
        Lifecycle {
            expire_silent_groups: true,
        }
    }
}

/// One check's evaluation service: the store, the reader, the host, the signals and the write phase.
pub struct EvaluationService<'a, S, R, H, G> {
    pub store: &'a S,
    pub reader: &'a R,
    pub host: &'a crate::Bound<'a, H>,
    pub signals: &'a G,
    pub parser: Arc<dyn Parser>,
    pub caches: &'a Caches,
    pub owner_key: String,
    pub writes: CheckWrites,
    pub lifecycle: Lifecycle,
}

type Transitions = Vec<TransitionResult>;

impl<'a, S, R, H, G> EvaluationService<'a, S, R, H, G>
where
    S: MonitorStore,
    R: Reader,
    H: Host,
    G: Signals,
{
    fn log(&self, level: Level, line: String) {
        self.signals.log(level, &line);
    }

    // ---- the write phase's plumbing -------------------------------------------------------------

    fn fail_fast(&self) -> Result<(), Fail> {
        match self.writes.refusal {
            Some(r) => Err(Fail::Fenced(r)),
            None => Ok(()),
        }
    }

    fn fenced<T>(&mut self, result: StoreResult<T>) -> Result<T, Fail> {
        match result {
            Ok(value) => Ok(value),
            Err(StoreError::Fenced(refusal)) => {
                if self.writes.refusal.is_none() {
                    self.writes.refusal = Some(refusal);
                    self.log(
                        Level::Warning,
                        format!(
                            "monitor.check_write_refused{} monitor_id={} reason={}: this replica writes \
                             nothing more for this check",
                            self.signals.words().field(&self.owner_key),
                            self.writes.fence.monitor_id,
                            refusal.as_str()
                        ),
                    );
                }
                Err(Fail::Fenced(refusal))
            }
            Err(StoreError::Database(e)) => Err(Fail::Store(e)),
        }
    }

    fn read<T>(result: StoreResult<T>) -> Result<T, Fail> {
        result.map_err(|e| match e {
            StoreError::Fenced(r) => Fail::Fenced(r),
            StoreError::Database(e) => Fail::Store(e),
        })
    }

    fn new_firing(&self, monitor: &Monitor, state: &str, started_at: Timestamp) -> Firing {
        let created = self.host.wall_now();
        Firing {
            id: self.host.new_uuid(),
            owner: RowOwner::Supplied(self.owner_key.clone()),
            monitor_id: monitor.id.clone(),
            state: state.to_string(),
            started_at,
            ended_at: None,
            query_value: None,
            evaluation_details: Json::Object(Vec::new()),
            group_dimensions: Json::Object(Vec::new()),
            fingerprint: compute_fingerprint(&monitor.id, &monitor.labels(), None),
            created_at: created,
            updated_at: created,
        }
    }

    /// `_deliver(_page_unless_silenced(..))` for a commit that opens `firing`.
    fn page_owed(&self, firing: &Firing, deliver: bool) -> Owed {
        if crate::monitor_write_scope::opened_page(firing) {
            Owed::Page {
                delivery_id: deliver.then(|| self.host.new_uuid()),
            }
        } else {
            Owed::Nothing
        }
    }

    /// `_deliver_resolution(closing)`.
    fn resolution_owed(&self, closing: &Firing) -> Owed {
        Owed::Resolution {
            delivery_id: self.host.new_uuid(),
            all_clear: pages(closing),
        }
    }

    /// Before the recovery that closes `closing` commits, its page must not be
    /// unattempted or being sent. The dispatcher reads the firing once, as a page's attempt begins; a
    /// page whose firing has closed by then goes out as one recovered breach and its all-clear sends
    /// nothing (`announces_recovered_breach`). So while the page waits for a send place,
    /// or a send holds it, on any replica, this try of the write phase is given up before anything of
    /// the close is written ([`Fail::PagePending`]); `run_monitor_check` waits outside it and tries
    /// again. Read only for a close the dispatcher could merge with its page (an open breach or
    /// synthetic no-data alert: not an each-new-row batch, an unhealthy episode or an expiry), only when
    /// the host bounds a wait ([`Host::page_wait_until`]), and within what is left of that bound. At the
    /// bound, or once the read runs out of it, the check commits its recoveries without waiting and
    /// says so once; when the process ends the wait ([`Host::page_wait_cut`]), it commits them without
    /// a word. A read within the bound that fails fails the check. A check that reaches the recovery
    /// past the bound (its query outlasted it) with the page never read reads it once, within
    /// [`PAST_BOUND_PAGE_READ_SECONDS`], a second its recovering groups' reads past the
    /// bound share: a page that went out commits the recovery without a word; one still pending, or a
    /// read that fails or finds the second spent, is said, as at the bound.
    async fn page_sent_before(&mut self, closing: &Firing) -> Result<(), Fail> {
        let mergeable = closing.state == STATE_FIRING
            && !closing
                .detail("each_new_row")
                .is_some_and(crate::pyjson::truthy)
            && !crate::monitor_health::is_unhealthy_episode(closing);
        let until = match self.host.page_wait_until() {
            Some(until) if mergeable && !self.writes.page_wait_over => until,
            _ => return Ok(()),
        };
        let budget = until - self.host.monotonic();
        let read = if budget > 0.0 {
            Self::read(self.store.page_pending(&closing.id, budget).await)?
        } else if self
            .writes
            .page_last_seen
            .as_ref()
            .is_some_and(|seen| seen.firing_id == closing.id)
        {
            PageRead::OutOfTime
        } else {
            // Past the bound with this page never read: one short read, so that a page sent long
            // before says nothing. The check's reads past the bound share one second; a read that
            // fails, or finds that second spent, is a page that could not be read.
            let now = self.host.monotonic();
            let left = *self
                .writes
                .page_reads_past_bound_until
                .get_or_insert(now + PAST_BOUND_PAGE_READ_SECONDS)
                - now;
            if left > 0.0 {
                self.store
                    .page_pending(&closing.id, left)
                    .await
                    .unwrap_or(PageRead::OutOfTime)
            } else {
                PageRead::OutOfTime
            }
        };
        let pending = match read {
            PageRead::NotPending => return Ok(()),
            PageRead::Pending(pending) => pending,
            PageRead::OutOfTime => {
                let seen = self
                    .writes
                    .page_last_seen
                    .take()
                    .filter(|seen| seen.firing_id == closing.id);
                self.page_wait_ended(closing, seen.as_ref());
                return Ok(());
            }
        };
        if self.host.page_wait_cut(&self.owner_key, &pending) {
            self.writes.page_wait_over = true;
            return Ok(());
        }
        if self.host.monotonic() >= until {
            self.page_wait_ended(closing, Some(&pending));
            return Ok(());
        }
        self.writes.page_last_seen = Some(pending.clone());
        Err(Fail::PagePending(pending))
    }

    /// The check's wait for pages reached its bound with `closing`'s page last
    /// seen unattempted or being sent (`seen`; none: no read of it finished in time). The check commits
    /// its recoveries from here on without waiting, and says so once.
    fn page_wait_ended(&mut self, closing: &Firing, seen: Option<&PagePending>) {
        self.writes.page_wait_over = true;
        let now = self.host.monotonic();
        let waited = self.writes.page_wait_began.map_or(0.0, |began| now - began);
        let (page, held_by) = match seen {
            Some(seen) => (seen.delivery_id.clone(), self.host.page_held_by(seen)),
            None => ("unknown".to_string(), "unread".to_string()),
        };
        self.log(
            Level::Warning,
            format!(
                "monitor_evaluator.handed_sends_unsent{} monitor_id={} firing={} page={page} held_by={held_by} \
                 waited={waited:.1}s: at the check's bound the firing's page was still unattempted or being sent, \
                 or could not be read; the check commits its recovery anyway, so the page and its all-clear may \
                 reach a receiver as one recovered breach",
                self.signals.words().field(&self.owner_key), self.writes.fence.monitor_id, closing.id
            ),
        );
    }

    /// A try given up for a page ([`Fail::PagePending`]) leaves behind the closes
    /// it had committed (`done`). The next try finds those firings closed and makes no transition of
    /// them, so they are counted now, once (`monitor_firings_total`), however the check ends, and
    /// carried to the try that completes ([`CheckWrites::carried`]).
    fn carry_closes<T>(
        &mut self,
        monitor: &Monitor,
        result: Result<T, Fail>,
        done: &[TransitionResult],
    ) -> Result<T, Fail> {
        if matches!(result, Err(Fail::PagePending(_))) {
            let closes: Transitions = done
                .iter()
                .filter(|t| t.firing.as_ref().is_some_and(|f| f.ended_at.is_some()))
                .cloned()
                .collect();
            self.emit_firings_metric(monitor, &closes);
            self.writes.carried.extend(closes);
        }
        result
    }

    /// The closes earlier tries committed and carried, first among the check's
    /// transitions, as a try that hadn't stopped would have had them (and offered once more with them).
    fn with_carried(&mut self, mut transitions: Transitions) -> Transitions {
        let carried = std::mem::take(&mut self.writes.carried);
        transitions.splice(0..0, carried);
        transitions
    }

    async fn create_firing_with_monitor_state(
        &mut self,
        firing: &Firing,
        new_state: &str,
        now: Timestamp,
        owed: Owed,
    ) -> Result<Firing, Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self
            .store
            .create_firing_with_monitor_state(&fence, firing, new_state, now, &owed)
            .await;
        let committed = self.fenced(result)?;
        self.writes.settle(
            &committed.value.id,
            &owed,
            committed.row_owed,
            &committed.delivery_ids,
        );
        Ok(committed.value)
    }

    async fn create_firing_only(&mut self, firing: &Firing, owed: Owed) -> Result<Firing, Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self.store.create_firing_only(&fence, firing, &owed).await;
        let committed = self.fenced(result)?;
        self.writes.settle(
            &committed.value.id,
            &owed,
            committed.row_owed,
            &committed.delivery_ids,
        );
        Ok(committed.value)
    }

    #[allow(clippy::too_many_arguments)]
    async fn close_firing_with_monitor_state(
        &mut self,
        firing_id: &str,
        terminal: &str,
        new_state: &str,
        now: Timestamp,
        ended_at: Timestamp,
        patch: Option<Json>,
        owed: Owed,
    ) -> Result<Option<Firing>, Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self
            .store
            .close_firing_with_monitor_state(
                &fence,
                firing_id,
                terminal,
                new_state,
                now,
                ended_at,
                patch.as_ref(),
                &owed,
            )
            .await;
        let committed = self.fenced(result)?;
        if committed.value.is_some() {
            self.writes.settle(
                firing_id,
                &owed,
                committed.row_owed,
                &committed.delivery_ids,
            );
        }
        Ok(committed.value)
    }

    async fn close_firing_only(
        &mut self,
        firing_id: &str,
        terminal: &str,
        ended_at: Timestamp,
        patch: Option<Json>,
        owed: Owed,
    ) -> Result<Option<Firing>, Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self
            .store
            .close_firing_only(&fence, firing_id, terminal, ended_at, patch.as_ref(), &owed)
            .await;
        let committed = self.fenced(result)?;
        if committed.value.is_some() {
            self.writes.settle(
                firing_id,
                &owed,
                committed.row_owed,
                &committed.delivery_ids,
            );
        }
        Ok(committed.value)
    }

    async fn close_firing(
        &mut self,
        firing_id: &str,
        terminal: &str,
        ended_at: Timestamp,
        patch: Option<Json>,
        owed: Owed,
    ) -> Result<Option<Firing>, Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let wall = self.host.wall_now();
        let result = self
            .store
            .close_firing(
                &fence,
                firing_id,
                terminal,
                ended_at,
                patch.as_ref(),
                &owed,
                wall,
            )
            .await;
        let committed = self.fenced(result)?;
        if committed.value.is_some() {
            self.writes.settle(
                firing_id,
                &owed,
                committed.row_owed,
                &committed.delivery_ids,
            );
        }
        Ok(committed.value)
    }

    async fn update_monitor_metadata_only(
        &mut self,
        new_state: &str,
        now: Timestamp,
    ) -> Result<(), Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self
            .store
            .update_monitor_metadata_only(&fence, new_state, now)
            .await;
        self.fenced(result)?;
        self.writes.fenced_writes += 1;
        Ok(())
    }

    async fn patch_open_firing_details(
        &mut self,
        firing_id: &str,
        patch: Json,
        now: Timestamp,
    ) -> Result<Option<Firing>, Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self
            .store
            .patch_open_firing_details(&fence, firing_id, &patch, now)
            .await;
        let value = self.fenced(result)?;
        self.writes.fenced_writes += 1;
        Ok(value)
    }

    async fn patch_with_monitor_state(
        &mut self,
        firing_id: &str,
        patch: Json,
        new_state: &str,
        now: Timestamp,
    ) -> Result<Option<Firing>, Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self
            .store
            .patch_open_firing_details_with_monitor_state(&fence, firing_id, &patch, new_state, now)
            .await;
        let value = self.fenced(result)?;
        self.writes.fenced_writes += 1;
        Ok(value)
    }

    async fn mark_no_data_range_triggered(
        &mut self,
        firing_id: &str,
        key: &str,
        extra: Json,
    ) -> Result<(), Fail> {
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self
            .store
            .mark_no_data_range_triggered(&fence, firing_id, key, &extra)
            .await;
        self.fenced(result)?;
        self.writes.fenced_writes += 1;
        Ok(())
    }

    async fn is_silenced(&self, monitor: &Monitor, at: Timestamp) -> Result<bool, Fail> {
        Ok(Self::read(self.store.active_silence(&monitor.id, at).await)?.is_some())
    }

    async fn active_firings(&self, monitor: &Monitor) -> Result<Vec<Firing>, Fail> {
        Self::read(self.store.active_firings(&monitor.id).await)
    }

    // ---- metrics ----------------------------------------------------------------------------------

    /// `_emit_firings_metric`.
    fn emit_firings_metric(&self, monitor: &Monitor, transitions: &[TransitionResult]) {
        for t in transitions {
            let Some(firing) = &t.firing else { continue };
            let state = if t.new_state == STATE_RECOVERING && firing.state == STATE_FIRING {
                STATE_RECOVERING
            } else {
                firing.state.as_str()
            };
            self.signals.count(
                signals::MONITOR_FIRINGS_TOTAL,
                &[
                    (crate::signal_names::CONTEXT_KEY, monitor.owner.effective()),
                    ("severity", &monitor.severity),
                    ("state", state),
                ],
                1.0,
            );
        }
    }

    /// `_finish_check`: mark a retried first attempt and emit the check's metrics.
    fn finish_check(
        &self,
        monitor: &Monitor,
        mut outcome: Outcome,
        check: Option<&ScheduledCheck>,
    ) -> Outcome {
        let retry = check.is_some_and(|c| c.retries(outcome.error()));
        let error = outcome.error().cloned();
        let label = match &error {
            Some(e) if e.text.starts_with(EACH_NEW_ROW_HOLD_PREFIX) || is_capacity_refusal(e) => {
                "held"
            }
            _ if retry => "retried",
            Some(_) => "evaluation_error",
            None if outcome.no_data() => "no_data",
            None => "success",
        };
        let template_id = if monitor.source_type == SOURCE_TYPE_TEMPLATE {
            monitor
                .source_config
                .get("template_id")
                .filter(|t| crate::pyjson::truthy(t))
                .map(py_str)
                .unwrap_or_else(|| "template".into())
        } else {
            monitor.source_type.clone()
        };
        let attrs = [
            (crate::signal_names::CONTEXT_KEY, monitor.owner.effective()),
            ("template_id", template_id.as_str()),
            ("result", label),
        ];
        self.signals
            .count(signals::MONITOR_EVALUATIONS_TOTAL, &attrs, 1.0);
        self.signals.histogram(
            signals::MONITOR_EVALUATION_DURATION_MS,
            outcome.duration_ms() as f64,
            &attrs,
        );
        if let Some(c) = check {
            if c.is_retry && !error.as_ref().is_some_and(is_capacity_refusal) {
                let result = if error.is_some() {
                    "failed"
                } else {
                    "recovered"
                };
                self.signals.count(
                    signals::MONITOR_EVALUATION_RETRIES_TOTAL,
                    &[
                        (crate::signal_names::CONTEXT_KEY, monitor.owner.effective()),
                        ("result", result),
                    ],
                    1.0,
                );
            }
        }
        if retry {
            outcome.set_retry();
        }
        outcome
    }

    // ---- evaluate --------------------------------------------------------------------------------

    /// `evaluate` or `evaluate_grouped` (by the monitor's group keys) at `evaluated_at`, else
    /// `check.at`. What this build can't run is a failed check that says what it is
    /// ([`unsupported_error`]), never a guess.
    pub async fn evaluate(
        &mut self,
        monitor: &Monitor,
        check: &ScheduledCheck,
        evaluated_at: Option<Timestamp>,
    ) -> Result<Outcome, Fail> {
        let at = evaluated_at.unwrap_or(check.at);
        let grouped = monitor.is_grouped();
        let reading = self.run_condition_reading(monitor, at).await?;
        let duration_ms = reading.duration_ms;
        let outcome = match (reading.result, reading.error) {
            (Some(result), None) => {
                if grouped {
                    self.map_grouped(monitor, &result, duration_ms)
                } else {
                    map_plain(&result, duration_ms, reading.read_cursor)
                }
            }
            (_, error) => Outcome::failed(
                grouped,
                error.unwrap_or_else(|| CheckError::own("condition evaluation failed")),
                duration_ms,
            ),
        };
        Ok(self.finish_check(monitor, outcome, Some(check)))
    }

    /// `unable_to_check`: the failed check of a point no query can read.
    pub fn unable_to_check(
        &self,
        monitor: &Monitor,
        error: &str,
        check: &ScheduledCheck,
    ) -> Outcome {
        let outcome = Outcome::failed(monitor.is_grouped(), CheckError::own(error), 0);
        self.finish_check(monitor, outcome, Some(check))
    }

    /// `_condition_bands`: an anomaly condition's stored bands for its current document; else None.
    /// Logs `condition.anomaly_band_lookup_outcome` (`ready`, `learning` or `stale`, by the machine's
    /// clock). Its document is `(monitor.source_config or
    /// {}).get("condition") or {}`, so a stored config that is set but isn't an object (a template's
    /// list of pairs, which `template_condition`'s `dict()` takes) raises `AttributeError` out of
    /// the check, as does what `has_anomaly` raises.
    async fn condition_bands(&self, monitor: &Monitor) -> Result<Option<Vec<AnomalyBand>>, Fail> {
        let config = &monitor.source_config;
        if crate::pyjson::truthy(config) && !matches!(config, Json::Object(_)) {
            return Err(Fail::Raised(format!(
                "AttributeError: '{}' object has no attribute 'get'",
                config.py_type()
            )));
        }
        let document = config
            .get("condition")
            .filter(|c| crate::pyjson::truthy(c))
            .cloned()
            .unwrap_or_else(|| Json::Object(Vec::new()));
        let anomaly = crate::monitor_anomaly_bands::has_anomaly(&document)
            .map_err(|raised| Fail::Raised(format!("{}: {}", raised.class, raised.text)))?;
        if !anomaly {
            return Ok(None);
        }
        let version = crate::monitor_anomaly_bands::band_version(&document);
        let bands = Self::read(self.store.anomaly_bands(&monitor.id, &version).await)?;
        let outcome = match bands.iter().map(|b| b.trained_at).min() {
            None => "learning",
            Some(oldest) => {
                let age = self.host.wall_now().unix_micros() - oldest.unix_micros();
                if age > crate::monitor_anomaly_bands::STALE_AFTER_SECONDS * 1_000_000 {
                    "stale"
                } else {
                    "ready"
                }
            }
        };
        self.log(
            Level::Info,
            format!(
                "condition.anomaly_band_lookup_outcome{} monitor_id={} lookup_outcome={outcome} bands={}",
                self.signals.words().field(&self.owner_key),
                monitor.id,
                bands.len()
            ),
        );
        Ok(Some(bands))
    }

    /// `_run_condition_reading`: the condition's result, or the check's error, with how long it took and
    /// the cursor an each-new-row check read.
    async fn run_condition_reading(
        &mut self,
        monitor: &Monitor,
        at: Timestamp,
    ) -> Result<Reading, Fail> {
        let doc = match condition_source(monitor) {
            Source::DoesNotCompile(reason) => {
                return Ok(Reading::failed(
                    CheckError::own(format!("Monitor definition does not compile: {reason}")),
                    0,
                ))
            }
            // Only a compilation error becomes a definition error here. Other failures abort the
            // check.
            Source::Raised(raised) => return Err(Fail::Raised(raised)),
            Source::Condition(doc) => *doc,
        };
        // The rest of `decode_condition_source`: its text checks, before any read.
        match text_checks(&doc, &*self.parser) {
            TextChecks::Pass => {}
            TextChecks::DoesNotCompile(reason) => {
                return Ok(Reading::failed(
                    CheckError::own(format!("Monitor definition does not compile: {reason}")),
                    0,
                ))
            }
            TextChecks::Unsupported(refusal) => {
                return Ok(Reading::failed(
                    CheckError::own(unsupported_error(&refusal)),
                    0,
                ))
            }
        }
        let started = self.host.monotonic();
        let started_wall = self.host.wall_now();
        let elapsed = |host: &crate::Bound<'_, H>| ((host.monotonic() - started) * 1000.0) as i64;
        let bands = self.condition_bands(monitor).await?;
        let mut cursor = None;
        if doc.mode == "each_new_row" {
            let now = started_wall.unix_micros() as f64 / 1_000_000.0;
            let scope = crate::monitor_conditions::read_scope(self.host, &self.owner_key);
            match ingested_at_not_ready(self.reader, self.caches, now, &scope).await {
                Readiness::Ready => {}
                Readiness::NotReady(text) => {
                    return Ok(Reading::failed(CheckError::own(text), elapsed(self.host)))
                }
                Readiness::Refused(failure) => {
                    return Ok(Reading::failed(
                        CheckError {
                            text: condition_query_error(&failure.message),
                            class: failure.class,
                        },
                        elapsed(self.host),
                    ))
                }
            }
            cursor = Self::read(self.store.row_cursor(&monitor.id).await)?;
        }
        let catalog = condition_catalog(
            self.reader,
            self.host,
            self.signals,
            self.caches,
            &self.owner_key,
        )
        .await
        .map_err(|e| Fail::Raised(format!("RollupCatalogError: {e}")))?;
        let routing = struct_ql::rollups::Routing {
            catalog: catalog.as_ref().clone(),
            now: self.host.wall_now(),
        };
        match self
            .evaluate_condition(doc, at, cursor.clone(), bands, routing)
            .await?
        {
            Err(NoResult::Condition(text)) => Ok(Reading::failed(
                CheckError::own(format!("The condition check failed: {text}")),
                elapsed(self.host),
            )),
            Err(NoResult::Unsupported(refusal)) => Ok(Reading::failed(
                CheckError::own(unsupported_error(&refusal)),
                elapsed(self.host),
            )),
            Ok((result, failure_class)) => match &result.error {
                Some(error) => Ok(Reading::failed(
                    CheckError {
                        text: condition_query_error(error),
                        class: failure_class.unwrap_or(crate::reader::ReadErrorClass::Other),
                    },
                    elapsed(self.host),
                )),
                None => Ok(Reading {
                    result: Some(result),
                    error: None,
                    duration_ms: elapsed(self.host),
                    read_cursor: cursor,
                }),
            },
        }
    }

    /// `evaluate_condition_source` and `evaluate_condition`: `check_condition`, then the attempts with
    /// the owner's Observation encodings (`with_current_encodings`) within the condition's deadline.
    /// `Ok(Err(_))` carries a condition error or an unsupported feature.
    async fn evaluate_condition(
        &self,
        doc: struct_ql::Monitor,
        at: Timestamp,
        cursor: Option<RowCursor>,
        bands: Option<Vec<AnomalyBand>>,
        routing: struct_ql::rollups::Routing,
    ) -> Result<Attempted, Fail> {
        let t = struct_ql::monitor_conditions::condition_check_time(&doc, at);
        match struct_ql::evaluate::check_condition(&doc, &*self.parser) {
            Ok(()) => {}
            Err(QlFail::Condition(e)) => return Ok(Err(NoResult::Condition(e.text().to_string()))),
            Err(QlFail::QueryFailed(text)) => return Ok(Err(NoResult::Condition(text))),
            Err(QlFail::Refused(r)) => return Ok(Err(NoResult::Unsupported(r))),
        }
        let deadline = crate::monitor_conditions::deadline(self.host);
        let named_sets = named_sets(self.host, &self.owner_key);
        let options = |observations: Observations| {
            attempt_options(
                named_sets.clone(),
                Some(
                    self.caches
                        .metric_types(&self.owner_key, self.host.monotonic()),
                ),
                observations,
                cursor.clone(),
                bands.clone(),
                routing.clone(),
            )
        };
        if !struct_ql::evaluate::reads_encodings(&doc) {
            return self
                .attempt(&deadline, doc, t, options(Observations::NoSource))
                .await;
        }
        let unavailable = |error: CheckError| -> Result<Attempted, Fail> {
            let result =
                struct_ql::evaluate::unavailable_result(&doc, t, cursor.clone(), error.text);
            Ok(Ok((result, Some(error.class))))
        };
        let load = || load_encodings(self.store, self.caches, self.signals, &self.owner_key);
        let mut observations = match self.within(&deadline, load()).await {
            Ok(catalog) => catalog,
            Err(error) => return unavailable(error),
        };
        loop {
            let attempt = self
                .attempt(
                    &deadline,
                    doc.clone(),
                    t,
                    options(Observations::Catalog(Arc::clone(&observations))),
                )
                .await?;
            if attempt.is_err() {
                // A ConditionError, or what this build can't run, leaves the loop before the version read.
                return Ok(attempt);
            }
            let version = async {
                self.store
                    .encoding_version()
                    .await
                    .map_err(|e| EncodingsUnavailable(self.store.driver_error_class(&e)))
            };
            let version = match self.within(&deadline, version).await {
                Ok(v) => v,
                Err(error) => return unavailable(error),
            };
            if version == observations.version {
                return Ok(attempt);
            }
            if deadline.remaining(self.host) <= 0.0 {
                return unavailable(CheckError::own(
                    struct_ql::compile::observation::PUBLISHED_DURING_EVERY_ATTEMPT,
                ));
            }
            observations = match self.within(&deadline, load()).await {
                Ok(catalog) => catalog,
                Err(error) => return unavailable(error),
            };
        }
    }

    /// `_encodings_read`: one Postgres read of the encodings or their version within the deadline: a
    /// read that starts or ends past it is the deadline's error, one that fails is
    /// `ENCODINGS_UNAVAILABLE` naming the error class in the wording of the check's read scope.
    async fn within<T>(
        &self,
        deadline: &crate::reader::Deadline,
        read: impl std::future::Future<Output = Result<T, EncodingsUnavailable>>,
    ) -> Result<T, CheckError> {
        if deadline.remaining(self.host) <= 0.0 {
            return Err(deadline.budget_error());
        }
        let value = read.await;
        if deadline.remaining(self.host) <= 0.0 {
            return Err(deadline.budget_error());
        }
        value.map_err(|e| {
            let scope = crate::monitor_conditions::read_scope(self.host, &self.owner_key);
            CheckError::own(
                struct_ql::compile::observation::encodings_unavailable_text_in(&scope.words, &e.0),
            )
        })
    }

    /// One attempt of the language, keeping the metric types it looked up in the process's cache.
    async fn attempt(
        &self,
        deadline: &crate::reader::Deadline,
        doc: struct_ql::Monitor,
        t: Timestamp,
        options: EvaluateOptions,
    ) -> Result<Attempted, Fail> {
        let attempt = run_language(
            self.reader,
            self.host,
            deadline,
            doc,
            t,
            &self.owner_key,
            options,
            Arc::clone(&self.parser),
        )
        .await;
        self.caches
            .put_metric_types(&self.owner_key, &attempt.looked_up, self.host.monotonic());
        match attempt.evaluated {
            Evaluated::Refused(Refusal::Condition(e)) => {
                Ok(Err(NoResult::Condition(e.text().to_string())))
            }
            Evaluated::Refused(other) => Ok(Err(NoResult::Unsupported(other))),
            Evaluated::Done {
                result,
                failure_class,
            } => Ok(Ok((result, failure_class))),
        }
    }

    /// `_evaluate_condition_grouped`'s mapping.
    fn map_grouped(
        &self,
        monitor: &Monitor,
        result: &ConditionResult,
        duration_ms: i64,
    ) -> Outcome {
        let failed = |text: String| Outcome::failed(true, CheckError::own(text), duration_ms);
        let keys = monitor.group_keys();
        if result.groups.len() > MAX_RESULT_GROUPS {
            return failed(format!(
                "The condition returned more than {MAX_RESULT_GROUPS} groups; narrow its filter or groupBy."
            ));
        }
        let mut groups = Vec::new();
        for group in &result.groups {
            let mut labels: Vec<&str> = group.labels.iter().map(|(k, _)| k.as_str()).collect();
            labels.sort_unstable();
            labels.dedup();
            let mut wanted: Vec<&str> = keys.iter().map(String::as_str).collect();
            wanted.sort_unstable();
            wanted.dedup();
            if labels != wanted {
                return failed(
                    "The condition's groups don't match the monitor's group keys.".into(),
                );
            }
            let value = match finite_value(group.value) {
                Ok(v) => v,
                Err(text) => return failed(text),
            };
            let dimensions = keys
                .iter()
                .map(|k| {
                    let v = group
                        .labels
                        .iter()
                        .find(|(l, _)| l == k)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    (k.clone(), v)
                })
                .collect();
            groups.push(GroupResult {
                dimensions,
                value,
                breached: group.breach && !group.missing,
                missing: group.missing,
                evidence: group.evidence.clone(),
            });
        }
        let no_data = groups.iter().all(|g| g.missing);
        let silence_breaches = no_data.then(|| fires_at_silence(monitor, &result.ungrouped));
        Outcome::Grouped(GroupedOutcome {
            groups: if no_data { Vec::new() } else { groups },
            error: None,
            no_data,
            empty_result: result.groups.is_empty(),
            silence_breaches,
            retry: false,
            observation: Some(observe_condition(result, true, no_data)),
            duration_ms,
        })
    }

    // ---- transition_state -------------------------------------------------------------------------

    /// `transition_state` (ungrouped).
    pub async fn transition_state(
        &mut self,
        monitor: &Monitor,
        result: &PlainResult,
        now: Timestamp,
        silences_at: Timestamp,
        check_id: &str,
    ) -> Result<Transitions, Fail> {
        let mut monitor = monitor.clone();
        let mut healed = if result.error.is_none() {
            self.heal(&monitor, now).await
        } else {
            Vec::new()
        };
        if result.error.is_none()
            && crate::monitor_conditions::is_each_new_row(&monitor.source_config)
        {
            let rows = self
                .transition_each_new_row(&monitor, result, now, silences_at)
                .await?;
            healed.extend(rows);
            // Batches never all-clear, but a lost health all-clear is re-driven here as on every
            // other successful check.
            healed.extend(self.reconcile_lost_all_clears(&monitor, now).await?);
            return Ok(healed);
        }
        let transitions = self
            .transition_state_inner(&mut monitor, result, now, silences_at)
            .await?;
        let mut transitions = self.with_carried(transitions);
        match &result.error {
            None => transitions.extend(self.reconcile_lost_all_clears(&monitor, now).await?),
            Some(error) => transitions.extend(
                self.note_failed_check(&monitor, &error.text, now, silences_at, check_id)
                    .await,
            ),
        }
        healed.extend(transitions);
        Ok(healed)
    }

    /// `_transition_each_new_row`: each check that emits rows alerts once, on its own batch firing,
    /// stored with the cursor in one compare-and-set transaction (`save_row_batch`). Open batches are
    /// handed to dispatch every check, at most 10 stay open (a check at the bound holds its cursor), a
    /// batch nothing took for 24 h closes as undelivered, a silenced monitor stores its batches closed,
    /// and records from before a change to each-new-row mode close as `monitor_mode_changed`.
    async fn transition_each_new_row(
        &mut self,
        monitor: &Monitor,
        result: &PlainResult,
        now: Timestamp,
        silences_at: Timestamp,
    ) -> Result<Transitions, Fail> {
        let is_silenced = self.is_silenced(monitor, silences_at).await?;
        let mut transitions: Transitions = Vec::new();
        let mut still_open = 0usize;
        for firing in self.active_firings(monitor).await? {
            if !firing
                .evaluation_details
                .get("each_new_row")
                .is_some_and(crate::pyjson::truthy)
            {
                // `_count_all_clear`: inside an evaluator check, a close of a paging firing gets its
                // commit line saying delivery=none.
                let owed = if pages(&firing) {
                    Owed::AllClearLine
                } else {
                    Owed::Nothing
                };
                self.close_firing_only(
                    &firing.id,
                    STATE_RESOLVED,
                    now,
                    Some(object(vec![(
                        "resolved_reason",
                        Json::Str("monitor_mode_changed".into()),
                    )])),
                    owed,
                )
                .await?;
                continue;
            }
            if firing.state != STATE_FIRING {
                continue;
            }
            if seconds_between(now, firing.started_at) >= UNDELIVERED_BATCH_SECONDS {
                self.log(
                    Level::Warning,
                    format!(
                        "monitor.row_batch_dispatch_outcome{} monitor_id={} firing_id={} outcome=undelivered",
                        self.signals.words().field(&self.owner_key), monitor.id, firing.id
                    ),
                );
                self.close_firing_only(
                    &firing.id,
                    STATE_RESOLVED,
                    now,
                    Some(object(vec![(
                        "resolved_reason",
                        Json::Str("each_new_row_undelivered".into()),
                    )])),
                    Owed::Nothing,
                )
                .await?;
                continue;
            }
            still_open += 1;
            let action = if is_silenced {
                TransitionAction::None
            } else {
                TransitionAction::DispatchFiring
            };
            transitions.push(TransitionResult::new(
                STATE_FIRING,
                action,
                Some(firing),
                is_silenced,
            ));
        }
        let (rows, cursor, read_cursor) = match &result.new_rows {
            Some(batch) => (
                batch.rows.as_slice(),
                batch.cursor.as_ref(),
                batch.read_cursor.as_ref(),
            ),
            None => (&[][..], None, None),
        };
        if !rows.is_empty() && result.breached && !is_silenced && still_open >= MAX_OPEN_ROW_BATCHES
        {
            let waiting = if rows.len() >= struct_ql::evaluate::MAX_NEW_ROWS {
                format!("{}+", rows.len())
            } else {
                rows.len().to_string()
            };
            self.log(
                Level::Warning,
                format!(
                    "monitor.row_batch_held{} monitor_id={} open_batches={still_open} rows_waiting={waiting}",
                    self.signals.words().field(&self.owner_key), monitor.id
                ),
            );
            self.update_monitor_metadata_only(STATE_FIRING, now).await?;
            self.emit_firings_metric(monitor, &transitions);
            return Ok(transitions);
        }
        let mut batch = None;
        // A batch the check breached on, whose details were made with its outcome (`map_plain`).
        if let Some(summary) = result.new_rows.as_ref().and_then(|b| b.details.clone()) {
            let mut details = vec![("each_new_row".to_string(), summary)];
            if is_silenced {
                details.push((
                    "resolved_reason".into(),
                    Json::Str("each_new_row_silenced".into()),
                ));
            }
            let state = if is_silenced {
                STATE_RESOLVED
            } else {
                STATE_FIRING
            };
            let mut firing = self.new_firing(monitor, state, now);
            firing.fingerprint =
                crate::monitor_batch_summary::new_rows_fingerprint(&monitor.id, rows);
            firing.ended_at = is_silenced.then_some(now);
            firing.query_value = Some(rows.len() as f64);
            firing.evaluation_details = Json::Object(details);
            batch = Some(firing);
        }
        let owed = match &batch {
            Some(firing) => self.page_owed(firing, !is_silenced),
            None => Owed::Nothing,
        };
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let wall = self.host.wall_now();
        let saved = self
            .store
            .save_row_batch(&fence, cursor, read_cursor, batch.as_ref(), &owed, wall)
            .await;
        let committed = self.fenced(saved)?;
        let saved = match committed.value {
            RowBatch::Saved(firing) => {
                match &firing {
                    Some(f) => self.writes.settle(
                        &f.id,
                        &owed,
                        committed.row_owed,
                        &committed.delivery_ids,
                    ),
                    None => self.writes.fenced_writes += 1,
                }
                firing.map(|f| *f)
            }
            RowBatch::Stale => {
                self.log(
                    Level::Warning,
                    format!(
                        "each new row: monitor {}'s cursor moved during this check (an overlapping check); \
                         dropping this check's {} rows, which that check stored",
                        monitor.id,
                        rows.len()
                    ),
                );
                // The overlapping check hands the open batches over this round.
                for t in transitions.iter_mut() {
                    t.action = TransitionAction::None;
                }
                None
            }
        };
        if let Some(firing) = &saved {
            self.log(
                Level::Info,
                format!(
                    "monitor.row_batch_saved{} monitor_id={} firing_id={} rows={} silenced={}",
                    self.signals.words().field(&self.owner_key),
                    monitor.id,
                    firing.id,
                    rows.len(),
                    py_bool(is_silenced)
                ),
            );
            if !is_silenced {
                transitions.push(TransitionResult::new(
                    STATE_FIRING,
                    TransitionAction::DispatchFiring,
                    Some(firing.clone()),
                    false,
                ));
            }
        }
        let state = if still_open > 0 || (saved.is_some() && !is_silenced) {
            STATE_FIRING
        } else {
            STATE_INACTIVE
        };
        self.update_monitor_metadata_only(state, now).await?;
        self.emit_firings_metric(monitor, &transitions);
        Ok(transitions)
    }

    async fn transition_state_inner(
        &mut self,
        monitor: &mut Monitor,
        result: &PlainResult,
        now: Timestamp,
        silences_at: Timestamp,
    ) -> Result<Transitions, Fail> {
        self.retire_orphaned_holds(monitor, now).await?;
        if let Some(error) = &result.error {
            self.pause_recovery(monitor, now, None).await?;
            let firing = self
                .record_terminal_firing(monitor, STATE_EVALUATION_ERROR, now, &error.text)
                .await?;
            let transitions = vec![TransitionResult::new(
                &monitor.current_state,
                TransitionAction::None,
                Some(firing),
                false,
            )];
            self.emit_firings_metric(monitor, &transitions);
            return Ok(transitions);
        }
        let is_silenced = self.is_silenced(monitor, silences_at).await?;
        if result.no_data {
            let transitions = self
                .handle_no_data(monitor, now, is_silenced, false, false, false)
                .await?;
            self.emit_firings_metric(monitor, &transitions);
            return Ok(transitions);
        }
        let mut transitions = self.close_no_data_artifacts(monitor, now).await?;
        let active = Self::read(self.store.active_firing(&monitor.id).await)?;
        let active = self
            .keep_alert_facts(active, result.value, result.evidence.as_ref(), now)
            .await?;
        let primary = if result.breached {
            let opening = opening_details(result.value, result.evidence.as_ref(), now)
                .map_err(Fail::Raised)?;
            self.handle_breach(monitor, active, now, result.value, is_silenced, opening)
                .await?
        } else {
            let recovered = self
                .handle_no_breach(monitor, active, now, is_silenced)
                .await;
            self.carry_closes(monitor, recovered, &transitions)?
        };
        transitions.push(primary);
        self.emit_firings_metric(monitor, &transitions);
        Ok(transitions)
    }

    /// `keep_alert_facts`: refresh an open firing's facts before its transition (best effort).
    async fn keep_alert_facts(
        &mut self,
        firing: Option<Firing>,
        value: Option<f64>,
        evidence: Option<&GroupEvidence>,
        now: Timestamp,
    ) -> Result<Option<Firing>, Fail> {
        let facts = facts_to_write(firing.as_ref(), value, evidence, now).map_err(Fail::Raised)?;
        let (Some(facts), Some(current)) = (facts, firing.as_ref()) else {
            return Ok(firing);
        };
        let patch = object(vec![(FACTS_KEY, facts)]);
        match self
            .patch_open_firing_details(&current.id, patch, now)
            .await
        {
            Ok(Some(patched)) => Ok(Some(patched)),
            Ok(None) => Ok(firing),
            Err(e) => {
                self.log(
                    Level::Warning,
                    format!(
                        "Alert facts write failed ({}){} firing {}; the check goes on",
                        e.class_name(),
                        self.signals.words().prose(&self.owner_key),
                        current.id
                    ),
                );
                Ok(firing)
            }
        }
    }

    async fn record_terminal_firing(
        &mut self,
        monitor: &Monitor,
        state: &str,
        now: Timestamp,
        error: &str,
    ) -> Result<Firing, Fail> {
        let mut firing = self.new_firing(monitor, state, now);
        firing.ended_at = Some(now);
        firing.evaluation_details =
            object(vec![("evaluation_error", Json::Str(error.to_string()))]);
        let current = monitor.current_state.clone();
        self.create_firing_with_monitor_state(&firing, &current, now, Owed::Nothing)
            .await
    }

    /// `_handle_breach` (ungrouped).
    async fn handle_breach(
        &mut self,
        monitor: &Monitor,
        active: Option<Firing>,
        now: Timestamp,
        value: Option<f64>,
        is_silenced: bool,
        opening: Vec<(String, Json)>,
    ) -> Result<TransitionResult, Fail> {
        let repeat = if is_silenced {
            TransitionAction::None
        } else {
            TransitionAction::DispatchRepeat
        };
        let page = if is_silenced {
            TransitionAction::None
        } else {
            TransitionAction::DispatchFiring
        };
        match breach_branch(monitor, active.as_ref(), now) {
            BreachBranch::StillFiring { in_hold } => {
                let Some(active) = active else {
                    return Err(Fail::Raised("no active firing".into()));
                };
                if in_hold {
                    self.patch_with_monitor_state(
                        &active.id,
                        object(vec![(RECOVERY_KEY, Json::Null)]),
                        STATE_FIRING,
                        now,
                    )
                    .await?;
                } else {
                    self.update_monitor_metadata_only(STATE_FIRING, now).await?;
                }
                Ok(TransitionResult::new(
                    STATE_FIRING,
                    repeat,
                    Some(active),
                    is_silenced,
                ))
            }
            BreachBranch::PendingElapsed => {
                let Some(active) = active else {
                    return Err(Fail::Raised("no active firing".into()));
                };
                let owed = Owed::Page {
                    delivery_id: (!is_silenced).then(|| self.host.new_uuid()),
                };
                self.fail_fast()?;
                let fence = self.writes.fence.clone();
                let result = self
                    .store
                    .transition_pending_to_firing_atomic(
                        &fence,
                        &active.id,
                        value,
                        STATE_FIRING,
                        now,
                        &owed,
                    )
                    .await;
                let committed = self.fenced(result)?;
                match committed.value {
                    None => Ok(TransitionResult::new(
                        STATE_FIRING,
                        TransitionAction::None,
                        Some(active),
                        is_silenced,
                    )),
                    Some(merged) => {
                        self.writes.settle(
                            &merged.id,
                            &owed,
                            committed.row_owed,
                            &committed.delivery_ids,
                        );
                        Ok(TransitionResult::new(
                            STATE_FIRING,
                            page,
                            Some(merged),
                            is_silenced,
                        ))
                    }
                }
            }
            BreachBranch::StillPending => {
                self.update_monitor_metadata_only(STATE_PENDING, now)
                    .await?;
                Ok(TransitionResult::new(
                    STATE_PENDING,
                    TransitionAction::None,
                    active,
                    is_silenced,
                ))
            }
            BreachBranch::Open { state } => {
                let mut firing = self.new_firing(monitor, state, now);
                firing.query_value = value;
                firing.evaluation_details = Json::Object(opening);
                let owed = self.page_owed(&firing, !is_silenced);
                let created = self
                    .create_firing_with_monitor_state(&firing, state, now, owed)
                    .await?;
                if state == STATE_FIRING {
                    Ok(TransitionResult::new(
                        STATE_FIRING,
                        page,
                        Some(created),
                        is_silenced,
                    ))
                } else {
                    Ok(TransitionResult::new(
                        STATE_PENDING,
                        TransitionAction::None,
                        Some(created),
                        is_silenced,
                    ))
                }
            }
        }
    }

    /// `_handle_no_breach` (ungrouped).
    async fn handle_no_breach(
        &mut self,
        monitor: &Monitor,
        active: Option<Firing>,
        now: Timestamp,
        is_silenced: bool,
    ) -> Result<TransitionResult, Fail> {
        let Some(active) = active else {
            self.update_monitor_metadata_only(STATE_INACTIVE, now)
                .await?;
            return Ok(TransitionResult::new(
                STATE_INACTIVE,
                TransitionAction::None,
                None,
                is_silenced,
            ));
        };
        if active.state == STATE_PENDING {
            self.close_firing_with_monitor_state(
                &active.id,
                STATE_PENDING,
                STATE_INACTIVE,
                now,
                now,
                None,
                Owed::Nothing,
            )
            .await?;
            return Ok(TransitionResult::new(
                STATE_INACTIVE,
                TransitionAction::None,
                None,
                is_silenced,
            ));
        }
        if active.state == STATE_FIRING {
            let mut close_patch = None;
            if monitor.recovery_for_seconds > 0 {
                let (marker, complete) = next_recovery_marker(monitor, &active, now);
                if !complete {
                    let held = self
                        .patch_with_monitor_state(
                            &active.id,
                            object(vec![(RECOVERY_KEY, marker)]),
                            STATE_RECOVERING,
                            now,
                        )
                        .await?;
                    return Ok(match held {
                        None => TransitionResult::new(
                            STATE_RESOLVED,
                            TransitionAction::None,
                            None,
                            is_silenced,
                        ),
                        Some(held) => {
                            let action = hold_action(&held, is_silenced);
                            TransitionResult::new(STATE_RECOVERING, action, Some(held), is_silenced)
                        }
                    });
                }
                close_patch = Some(object(vec![(RECOVERY_KEY, marker)]));
            }
            self.page_sent_before(&active).await?;
            let owed = self.resolution_owed(&active);
            let closed = self
                .close_firing_with_monitor_state(
                    &active.id,
                    STATE_RESOLVED,
                    STATE_RESOLVED,
                    now,
                    now,
                    close_patch,
                    owed,
                )
                .await?;
            return Ok(
                match self
                    .emit_resolution(monitor, closed, STATE_RESOLVED)
                    .await?
                {
                    Some(resolved) => resolved,
                    None => TransitionResult::new(
                        STATE_RESOLVED,
                        TransitionAction::None,
                        None,
                        is_silenced,
                    ),
                },
            );
        }
        self.update_monitor_metadata_only(STATE_INACTIVE, now)
            .await?;
        Ok(TransitionResult::new(
            STATE_INACTIVE,
            TransitionAction::None,
            None,
            is_silenced,
        ))
    }

    /// `_emit_resolution`: the all-clear on the winning side of a close.
    async fn emit_resolution(
        &mut self,
        monitor: &Monitor,
        closed: Option<Firing>,
        new_state: &str,
    ) -> Result<Option<TransitionResult>, Fail> {
        let Some(closed) = closed else {
            return Ok(None);
        };
        let announced = Self::read(self.store.was_announced(&monitor.id, &closed.id).await)?;
        let action = if announced {
            TransitionAction::DispatchResolved
        } else {
            TransitionAction::None
        };
        Ok(Some(TransitionResult::new(
            new_state,
            action,
            Some(closed),
            !announced,
        )))
    }

    // Recovery holds.

    /// `_pause_recovery`.
    async fn pause_recovery(
        &mut self,
        monitor: &Monitor,
        now: Timestamp,
        firings: Option<Vec<Firing>>,
    ) -> Result<(), Fail> {
        if monitor.recovery_for_seconds <= 0 {
            return Ok(());
        }
        let firings = match firings {
            Some(f) => f,
            None => self.active_firings(monitor).await?,
        };
        for firing in firings {
            if let Some(patch) = paused_marker(&firing, now) {
                self.patch_open_firing_details(
                    &firing.id,
                    object(vec![(RECOVERY_KEY, patch)]),
                    now,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// `retire_recovery_holds`.
    async fn retire_recovery_holds(
        &mut self,
        monitor: &Monitor,
        now: Timestamp,
    ) -> Result<(), Fail> {
        let opens = self.active_firings(monitor).await?;
        let held: Vec<Firing> = opens
            .into_iter()
            .filter(|f| recovery_marker(f).is_some())
            .collect();
        if held.is_empty() {
            return Ok(());
        }
        for firing in held {
            self.patch_open_firing_details(
                &firing.id,
                object(vec![(RECOVERY_KEY, Json::Null)]),
                now,
            )
            .await?;
        }
        self.active_firings(monitor).await?;
        Ok(())
    }

    /// `_retire_orphaned_holds`: a monitor reading `recovering` without a hold.
    async fn retire_orphaned_holds(
        &mut self,
        monitor: &mut Monitor,
        now: Timestamp,
    ) -> Result<(), Fail> {
        if monitor.recovery_for_seconds > 0 || monitor.current_state != STATE_RECOVERING {
            return Ok(());
        }
        self.retire_recovery_holds(monitor, now).await?;
        let opens = self.active_firings(monitor).await?;
        monitor.current_state = compute_overall_state(&opens).to_string();
        Ok(())
    }

    // ---- no data ----------------------------------------------------------------------------------

    /// `_handle_no_data`.
    #[allow(clippy::too_many_arguments)]
    async fn handle_no_data(
        &mut self,
        monitor: &Monitor,
        now: Timestamp,
        is_silenced: bool,
        mut floor_silence: bool,
        floor_rule: bool,
        floor_recovered: bool,
    ) -> Result<Transitions, Fail> {
        self.pause_recovery(monitor, now, None).await?;
        let existing = Self::read(self.store.open_no_data_range(&monitor.id).await)?;
        let range_floor = existing
            .as_ref()
            .is_some_and(|r| r.detail("floor_silence").is_some_and(crate::pyjson::truthy));
        if floor_rule && range_floor {
            floor_silence = true;
        }
        let mut floor_since: Option<Timestamp> = None;
        let mut existing = existing;
        if floor_silence && existing.is_some() {
            let range = existing
                .clone()
                .ok_or_else(|| Fail::Raised("no range".into()))?;
            floor_since = range
                .detail("floor_silence_since")
                .and_then(parse_details_time);
            if floor_since.is_none() {
                floor_since = Some(now);
                self.mark_no_data_range_triggered(
                    &range.id,
                    "floor_silence",
                    object(vec![("floor_silence_since", Json::Str(now.isoformat()))]),
                )
                .await?;
            }
        } else if let Some(range) = existing.clone().filter(|_| range_floor) {
            if range
                .detail("floor_silence_since")
                .is_some_and(|v| !matches!(v, Json::Null))
            {
                self.mark_no_data_range_triggered(
                    &range.id,
                    "floor_silence",
                    object(vec![("floor_silence_since", Json::Null)]),
                )
                .await?;
            }
            if floor_recovered {
                if let Some(recovered) = self
                    .clear_no_data_alert(monitor, now, "data_resumed", true)
                    .await?
                {
                    return Ok(recovered);
                }
            }
        }
        if existing.is_none() {
            let mut range = self.new_firing(monitor, STATE_NO_DATA, now);
            if floor_silence {
                range.evaluation_details = object(vec![
                    ("floor_silence", Json::Bool(true)),
                    ("floor_silence_since", Json::Str(now.isoformat())),
                ]);
            }
            let current = monitor.current_state.clone();
            let created = self
                .create_firing_with_monitor_state(&range, &current, now, Owed::Nothing)
                .await?;
            if !floor_silence {
                return Ok(vec![TransitionResult::new(
                    &current,
                    TransitionAction::None,
                    Some(created),
                    is_silenced,
                )]);
            }
            existing = Some(created);
            floor_since = Some(now);
        }
        let range = existing.ok_or_else(|| Fail::Raised("no range".into()))?;
        if let Some(results) = self
            .maybe_trigger_no_data_timeout(
                monitor,
                &range,
                now,
                is_silenced,
                floor_silence,
                floor_since,
            )
            .await?
        {
            return Ok(results);
        }
        let current = monitor.current_state.clone();
        self.update_monitor_metadata_only(&current, now).await?;
        Ok(vec![TransitionResult::new(
            &current,
            TransitionAction::None,
            Some(range),
            is_silenced,
        )])
    }

    /// `_maybe_trigger_no_data_timeout`.
    async fn maybe_trigger_no_data_timeout(
        &mut self,
        monitor: &Monitor,
        range: &Firing,
        now: Timestamp,
        is_silenced: bool,
        floor_silence: bool,
        floor_since: Option<Timestamp>,
    ) -> Result<Option<Transitions>, Fail> {
        let behavior = if floor_silence {
            NO_DATA_BEHAVIOR_ALERT.to_string()
        } else if monitor.no_data_behavior.is_empty() {
            NO_DATA_BEHAVIOR_IGNORE.to_string()
        } else {
            monitor.no_data_behavior.clone()
        };
        if behavior == NO_DATA_BEHAVIOR_IGNORE {
            return self
                .clear_no_data_alert(monitor, now, "no_data_behavior_changed", false)
                .await;
        }
        if !timeout_reached(monitor, range, now, floor_silence, floor_since) {
            return Ok(None);
        }
        if behavior == NO_DATA_BEHAVIOR_RESOLVE {
            if range
                .detail("triggered_resolution")
                .is_some_and(crate::pyjson::truthy)
            {
                return Ok(None);
            }
            return Ok(Some(
                self.trigger_no_data_resolve(monitor, range, now, is_silenced)
                    .await?,
            ));
        }
        if behavior == NO_DATA_BEHAVIOR_ALERT {
            if range
                .detail("triggered_alert")
                .is_some_and(crate::pyjson::truthy)
            {
                if let Some(repeated) = self
                    .repeat_no_data_alert(monitor, now, is_silenced, floor_silence)
                    .await?
                {
                    return Ok(Some(repeated));
                }
            }
            return Ok(Some(vec![
                self.trigger_no_data_alert(monitor, range, now, is_silenced, floor_silence)
                    .await?,
            ]));
        }
        self.log(
            Level::Warning,
            format!(
                "Unknown no_data_behavior={} for monitor={}; treating as ignore",
                struct_ql::pyfmt::str_repr(&behavior),
                monitor.id
            ),
        );
        Ok(None)
    }

    /// `_trigger_no_data_resolve`.
    async fn trigger_no_data_resolve(
        &mut self,
        monitor: &Monitor,
        range: &Firing,
        now: Timestamp,
        is_silenced: bool,
    ) -> Result<Transitions, Fail> {
        let open = self.active_firings(monitor).await?;
        let to_close: Vec<Firing> = open
            .into_iter()
            .filter(|f| f.state == STATE_PENDING || f.state == STATE_FIRING)
            .collect();
        let marker = object(vec![("resolved_at", Json::Str(now.isoformat()))]);
        if to_close.is_empty() {
            let current = monitor.current_state.clone();
            self.update_monitor_metadata_only(&current, now).await?;
            self.mark_no_data_range_triggered(&range.id, "triggered_resolution", marker)
                .await?;
            return Ok(vec![TransitionResult::new(
                &current,
                TransitionAction::None,
                Some(range.clone()),
                is_silenced,
            )]);
        }
        let mut results = Vec::new();
        for firing in to_close {
            let gate = self.page_sent_before(&firing).await;
            self.carry_closes(monitor, gate, &results)?;
            let owed = self.resolution_owed(&firing);
            let patch = object(vec![(
                "resolved_reason",
                Json::Str("no_data_timeout".into()),
            )]);
            let closed = self
                .close_firing_only(&firing.id, STATE_RESOLVED, now, Some(patch), owed)
                .await?;
            if let Some(resolved) = self
                .emit_resolution(monitor, closed, STATE_INACTIVE)
                .await?
            {
                results.push(resolved);
            }
        }
        self.update_monitor_metadata_only(STATE_INACTIVE, now)
            .await?;
        self.mark_no_data_range_triggered(&range.id, "triggered_resolution", marker)
            .await?;
        Ok(results)
    }

    /// `_clear_no_data_alert`: close an open synthetic no-data alert (`floor_only`: a floor's).
    async fn clear_no_data_alert(
        &mut self,
        monitor: &Monitor,
        now: Timestamp,
        reason: &str,
        floor_only: bool,
    ) -> Result<Option<Transitions>, Fail> {
        let open = self.active_firings(monitor).await?;
        let Some(synthetic) = open
            .iter()
            .find(|f| is_synthetic_alert(f) && (!floor_only || is_floor_alert(f)))
            .cloned()
        else {
            return Ok(None);
        };
        self.page_sent_before(&synthetic).await?;
        let owed = self.resolution_owed(&synthetic);
        let patch = object(vec![("resolved_reason", Json::Str(reason.into()))]);
        let closed = self
            .close_firing_only(&synthetic.id, STATE_RESOLVED, now, Some(patch), owed)
            .await?;
        let rest: Vec<Firing> = open.into_iter().filter(|f| f.id != synthetic.id).collect();
        let residual = compute_overall_state(&rest);
        let mut results = Vec::new();
        if let Some(resolved) = self.emit_resolution(monitor, closed, residual).await? {
            results.push(resolved);
        }
        self.update_monitor_metadata_only(residual, now).await?;
        Ok(Some(results))
    }

    /// `_repeat_no_data_alert`.
    async fn repeat_no_data_alert(
        &mut self,
        monitor: &Monitor,
        now: Timestamp,
        is_silenced: bool,
        floor_silence: bool,
    ) -> Result<Option<Transitions>, Fail> {
        let open = self.active_firings(monitor).await?;
        let Some(synthetic) = open.into_iter().find(is_synthetic_alert) else {
            return Ok(None);
        };
        let synthetic = self.mark_floor_alert(synthetic, now, floor_silence).await?;
        self.update_monitor_metadata_only(STATE_FIRING, now).await?;
        let action = if is_silenced {
            TransitionAction::None
        } else {
            TransitionAction::DispatchRepeat
        };
        Ok(Some(vec![TransitionResult::new(
            STATE_FIRING,
            action,
            Some(synthetic),
            is_silenced,
        )]))
    }

    /// `_trigger_no_data_alert`.
    async fn trigger_no_data_alert(
        &mut self,
        monitor: &Monitor,
        range: &Firing,
        now: Timestamp,
        is_silenced: bool,
        floor_silence: bool,
    ) -> Result<TransitionResult, Fail> {
        let open = self.active_firings(monitor).await?;
        let synthetic = match open.into_iter().find(is_synthetic_alert) {
            None => {
                let mut firing = self.new_firing(monitor, STATE_FIRING, now);
                firing.fingerprint = compute_fingerprint(
                    &monitor.id,
                    &monitor.labels(),
                    Some(&object(vec![("_no_data_alert", Json::Str("1".into()))])),
                );
                let mut details = vec![
                    ("no_data_alert", Json::Bool(true)),
                    ("synthetic", Json::Bool(true)),
                    (
                        "no_data_range_started_at",
                        Json::Str(range.started_at.isoformat()),
                    ),
                ];
                if floor_silence {
                    details.push(("floor_silence", Json::Bool(true)));
                }
                firing.evaluation_details = object(details);
                let owed = self.page_owed(&firing, !is_silenced);
                self.create_firing_with_monitor_state(&firing, STATE_FIRING, now, owed)
                    .await?
            }
            Some(existing) => {
                let synthetic = self.mark_floor_alert(existing, now, floor_silence).await?;
                self.update_monitor_metadata_only(STATE_FIRING, now).await?;
                synthetic
            }
        };
        if !is_silenced {
            let mut extra = vec![("alerted_at", Json::Str(now.isoformat()))];
            if floor_silence {
                extra.push(("floor_silence", Json::Bool(true)));
            }
            self.mark_no_data_range_triggered(&range.id, "triggered_alert", object(extra))
                .await?;
        }
        let action = if is_silenced {
            TransitionAction::None
        } else {
            TransitionAction::DispatchFiring
        };
        Ok(TransitionResult::new(
            STATE_FIRING,
            action,
            Some(synthetic),
            is_silenced,
        ))
    }

    /// `_mark_floor_alert`.
    async fn mark_floor_alert(
        &mut self,
        synthetic: Firing,
        now: Timestamp,
        floor_silence: bool,
    ) -> Result<Firing, Fail> {
        if !floor_silence || is_floor_alert(&synthetic) {
            return Ok(synthetic);
        }
        let patched = self
            .patch_open_firing_details(
                &synthetic.id,
                object(vec![("floor_silence", Json::Bool(true))]),
                now,
            )
            .await?;
        Ok(patched.unwrap_or(synthetic))
    }

    /// `_close_no_data_artifacts`: data resumed.
    async fn close_no_data_artifacts(
        &mut self,
        monitor: &Monitor,
        now: Timestamp,
    ) -> Result<Transitions, Fail> {
        let mut out = Vec::new();
        for firing in self.active_firings(monitor).await? {
            if !firing
                .detail("no_data_alert")
                .is_some_and(crate::pyjson::truthy)
                || firing.state != STATE_FIRING
            {
                continue;
            }
            let gate = self.page_sent_before(&firing).await;
            self.carry_closes(monitor, gate, &out)?;
            let owed = self.resolution_owed(&firing);
            let patch = object(vec![("resolved_reason", Json::Str("data_resumed".into()))]);
            let closed = self
                .close_firing(&firing.id, STATE_RESOLVED, now, Some(patch), owed)
                .await?;
            if let Some(resolved) = self
                .emit_resolution(monitor, closed, STATE_RESOLVED)
                .await?
            {
                out.push(resolved);
            }
        }
        if let Some(range) = Self::read(self.store.open_no_data_range(&monitor.id).await)? {
            self.close_firing(&range.id, STATE_NO_DATA, now, None, Owed::Nothing)
                .await?;
        }
        Ok(out)
    }

    // ---- grouped ----------------------------------------------------------------------------------

    /// `transition_state_grouped`.
    pub async fn transition_state_grouped(
        &mut self,
        monitor: &Monitor,
        outcome: &GroupedOutcome,
        now: Timestamp,
        silences_at: Timestamp,
        check_id: &str,
    ) -> Result<Transitions, Fail> {
        let mut monitor = monitor.clone();
        let mut healed = if outcome.error.is_none() {
            self.heal(&monitor, now).await
        } else {
            Vec::new()
        };
        let transitions = self
            .transition_state_grouped_inner(&mut monitor, outcome, now, silences_at)
            .await?;
        let mut transitions = self.with_carried(transitions);
        match &outcome.error {
            None => transitions.extend(self.reconcile_lost_all_clears(&monitor, now).await?),
            Some(error) => transitions.extend(
                self.note_failed_check(&monitor, &error.text, now, silences_at, check_id)
                    .await,
            ),
        }
        healed.extend(transitions);
        Ok(healed)
    }

    async fn transition_state_grouped_inner(
        &mut self,
        monitor: &mut Monitor,
        outcome: &GroupedOutcome,
        now: Timestamp,
        silences_at: Timestamp,
    ) -> Result<Transitions, Fail> {
        self.retire_orphaned_holds(monitor, now).await?;
        if let Some(error) = &outcome.error {
            self.pause_recovery(monitor, now, None).await?;
            let firing = self
                .record_terminal_firing(monitor, STATE_EVALUATION_ERROR, now, &error.text)
                .await?;
            let transitions = vec![TransitionResult::new(
                &monitor.current_state,
                TransitionAction::None,
                Some(firing),
                false,
            )];
            self.emit_firings_metric(monitor, &transitions);
            return Ok(transitions);
        }
        let is_silenced = self.is_silenced(monitor, silences_at).await?;
        if outcome.no_data && outcome.groups.is_empty() {
            let floor_rule = outcome.silence_breaches == Some(true);
            let mut transitions = self
                .handle_no_data(
                    monitor,
                    now,
                    is_silenced,
                    floor_rule && outcome.empty_result,
                    floor_rule,
                    outcome.silence_breaches == Some(false),
                )
                .await?;
            if self.lifecycle.expire_silent_groups {
                let still_open = self.active_firings(monitor).await?;
                let missing: Vec<Vec<(String, String)>> = still_open
                    .iter()
                    .map(|f| canonical_group_key(&f.dimensions()))
                    .collect();
                let expired = self
                    .expire_missing_groups(monitor, still_open, &missing, now)
                    .await?;
                let any_expired = !expired.is_empty();
                transitions.extend(expired);
                let gap_state = compute_overall_state(&self.active_firings(monitor).await?);
                if any_expired || gap_state != monitor.current_state {
                    self.update_monitor_metadata_only(gap_state, now).await?;
                }
            }
            self.emit_firings_metric(monitor, &transitions);
            return Ok(transitions);
        }
        let mut transitions = self.close_no_data_artifacts(monitor, now).await?;
        let pre_active = self.active_firings(monitor).await?;
        let mut seen: Vec<Vec<(String, String)>> = Vec::new();
        let mut missing: Vec<Vec<(String, String)>> = Vec::new();
        for group in &outcome.groups {
            let key = canonical_group_key(&group.dimensions);
            seen.push(key.clone());
            let dims = group.dimensions_json();
            let active = Self::read(self.store.active_firing_for_group(&monitor.id, &dims).await)?;
            if group.missing {
                if let Some(active) = active {
                    self.pause_recovery(monitor, now, Some(vec![active]))
                        .await?;
                }
                missing.push(key);
                continue;
            }
            if let Some(a) = active.as_ref().filter(|a| missing_since(a).is_some()) {
                let id = a.id.clone();
                self.patch_open_firing_details(
                    &id,
                    object(vec![(MISSING_SINCE_KEY, Json::Null)]),
                    now,
                )
                .await?;
            }
            let active = self
                .keep_alert_facts(active, group.value, group.evidence.as_ref(), now)
                .await?;
            let t = if group.breached {
                let opening = opening_details(group.value, group.evidence.as_ref(), now)
                    .map_err(Fail::Raised)?;
                self.handle_breach_for_group(monitor, group, active, now, is_silenced, opening)
                    .await?
            } else {
                let recovered = self
                    .handle_no_breach_for_group(monitor, active, now, is_silenced)
                    .await;
                self.carry_closes(monitor, recovered, &transitions)?
            };
            transitions.push(t);
        }
        for firing in pre_active {
            let dims = firing.dimensions();
            if dims.is_empty() {
                continue;
            }
            let key = canonical_group_key(&dims);
            if seen.contains(&key) {
                continue;
            }
            self.pause_recovery(monitor, now, Some(vec![firing]))
                .await?;
            missing.push(key);
        }
        if !missing.is_empty() && self.lifecycle.expire_silent_groups {
            let open = self.active_firings(monitor).await?;
            transitions.extend(
                self.expire_missing_groups(monitor, open, &missing, now)
                    .await?,
            );
        }
        let overall = compute_overall_state(&self.active_firings(monitor).await?);
        self.update_monitor_metadata_only(overall, now).await?;
        self.emit_firings_metric(monitor, &transitions);
        Ok(transitions)
    }

    /// `_handle_breach_for_group`.
    async fn handle_breach_for_group(
        &mut self,
        monitor: &Monitor,
        group: &GroupResult,
        active: Option<Firing>,
        now: Timestamp,
        is_silenced: bool,
        opening: Vec<(String, Json)>,
    ) -> Result<TransitionResult, Fail> {
        let repeat = if is_silenced {
            TransitionAction::None
        } else {
            TransitionAction::DispatchRepeat
        };
        let page = if is_silenced {
            TransitionAction::None
        } else {
            TransitionAction::DispatchFiring
        };
        match breach_branch(monitor, active.as_ref(), now) {
            BreachBranch::StillFiring { in_hold } => {
                let Some(active) = active else {
                    return Err(Fail::Raised("no active firing".into()));
                };
                if in_hold {
                    self.patch_open_firing_details(
                        &active.id,
                        object(vec![(RECOVERY_KEY, Json::Null)]),
                        now,
                    )
                    .await?;
                }
                Ok(TransitionResult::new(
                    STATE_FIRING,
                    repeat,
                    Some(active),
                    is_silenced,
                ))
            }
            BreachBranch::PendingElapsed => {
                let Some(active) = active else {
                    return Err(Fail::Raised("no active firing".into()));
                };
                let owed = Owed::Page {
                    delivery_id: (!is_silenced).then(|| self.host.new_uuid()),
                };
                self.fail_fast()?;
                let fence = self.writes.fence.clone();
                let result = self
                    .store
                    .transition_pending_to_firing_only(&fence, &active.id, group.value, now, &owed)
                    .await;
                let committed = self.fenced(result)?;
                match committed.value {
                    None => Ok(TransitionResult::new(
                        STATE_FIRING,
                        TransitionAction::None,
                        Some(active),
                        is_silenced,
                    )),
                    Some(merged) => {
                        self.writes.settle(
                            &merged.id,
                            &owed,
                            committed.row_owed,
                            &committed.delivery_ids,
                        );
                        Ok(TransitionResult::new(
                            STATE_FIRING,
                            page,
                            Some(merged),
                            is_silenced,
                        ))
                    }
                }
            }
            BreachBranch::StillPending => Ok(TransitionResult::new(
                STATE_PENDING,
                TransitionAction::None,
                active,
                is_silenced,
            )),
            BreachBranch::Open { state } => {
                let dims = group.dimensions_json();
                let mut firing = self.new_firing(monitor, state, now);
                firing.fingerprint =
                    compute_fingerprint(&monitor.id, &monitor.labels(), Some(&dims));
                firing.query_value = group.value;
                firing.group_dimensions = dims;
                let mut details =
                    vec![("managed_group_identity_version".to_string(), Json::Int(1))];
                for (k, v) in opening {
                    match details.iter_mut().find(|(d, _)| *d == k) {
                        Some(slot) => slot.1 = v,
                        None => details.push((k, v)),
                    }
                }
                firing.evaluation_details = Json::Object(details);
                let owed = self.page_owed(&firing, !is_silenced);
                let created = self.create_firing_only(&firing, owed).await?;
                if state == STATE_FIRING {
                    Ok(TransitionResult::new(
                        STATE_FIRING,
                        page,
                        Some(created),
                        is_silenced,
                    ))
                } else {
                    Ok(TransitionResult::new(
                        STATE_PENDING,
                        TransitionAction::None,
                        Some(created),
                        is_silenced,
                    ))
                }
            }
        }
    }

    /// `_handle_no_breach_for_group`.
    async fn handle_no_breach_for_group(
        &mut self,
        monitor: &Monitor,
        active: Option<Firing>,
        now: Timestamp,
        is_silenced: bool,
    ) -> Result<TransitionResult, Fail> {
        let Some(active) = active else {
            return Ok(TransitionResult::new(
                STATE_INACTIVE,
                TransitionAction::None,
                None,
                is_silenced,
            ));
        };
        if active.state == STATE_PENDING {
            self.close_firing_only(&active.id, STATE_PENDING, now, None, Owed::Nothing)
                .await?;
            return Ok(TransitionResult::new(
                STATE_INACTIVE,
                TransitionAction::None,
                None,
                is_silenced,
            ));
        }
        if active.state == STATE_FIRING {
            let mut close_patch = None;
            if monitor.recovery_for_seconds > 0 {
                let (marker, complete) = next_recovery_marker(monitor, &active, now);
                if !complete {
                    let held = self
                        .patch_open_firing_details(
                            &active.id,
                            object(vec![(RECOVERY_KEY, marker)]),
                            now,
                        )
                        .await?;
                    return Ok(match held {
                        None => TransitionResult::new(
                            STATE_RESOLVED,
                            TransitionAction::None,
                            None,
                            is_silenced,
                        ),
                        Some(held) => {
                            let action = hold_action(&held, is_silenced);
                            TransitionResult::new(STATE_RECOVERING, action, Some(held), is_silenced)
                        }
                    });
                }
                close_patch = Some(object(vec![(RECOVERY_KEY, marker)]));
            }
            self.page_sent_before(&active).await?;
            let owed = self.resolution_owed(&active);
            let closed = self
                .close_firing_only(&active.id, STATE_RESOLVED, now, close_patch, owed)
                .await?;
            return Ok(
                match self
                    .emit_resolution(monitor, closed, STATE_RESOLVED)
                    .await?
                {
                    Some(resolved) => resolved,
                    None => TransitionResult::new(
                        STATE_RESOLVED,
                        TransitionAction::None,
                        None,
                        is_silenced,
                    ),
                },
            );
        }
        Ok(TransitionResult::new(
            STATE_INACTIVE,
            TransitionAction::None,
            None,
            is_silenced,
        ))
    }

    /// Expire groups that have been missing long enough.
    async fn expire_missing_groups(
        &mut self,
        monitor: &Monitor,
        open: Vec<Firing>,
        missing: &[Vec<(String, String)>],
        now: Timestamp,
    ) -> Result<Transitions, Fail> {
        if !self.lifecycle.expire_silent_groups {
            return Ok(Vec::new());
        }
        let window = if monitor.group_expiry_seconds == 0 {
            DEFAULT_GROUP_EXPIRY_SECONDS
        } else {
            monitor.group_expiry_seconds
        };
        let mut results = Vec::new();
        for firing in open {
            let dims = firing.dimensions();
            if dims.is_empty() || (firing.state != STATE_PENDING && firing.state != STATE_FIRING) {
                continue;
            }
            if !missing.contains(&canonical_group_key(&dims)) {
                continue;
            }
            let Some(since) = missing_since(&firing) else {
                self.patch_open_firing_details(
                    &firing.id,
                    object(vec![(MISSING_SINCE_KEY, Json::Str(now.isoformat()))]),
                    now,
                )
                .await?;
                continue;
            };
            if seconds_between(now, since) < window as f64 {
                continue;
            }
            let owed = self.resolution_owed(&firing);
            let patch = object(vec![
                ("expired_reason", Json::Str("stopped_reporting".into())),
                ("expired_after_seconds", Json::Int(i128::from(window))),
            ]);
            let closed = self
                .close_firing_only(&firing.id, STATE_EXPIRED, now, Some(patch), owed)
                .await?;
            if let Some(expired) = self.emit_resolution(monitor, closed, STATE_EXPIRED).await? {
                self.log(
                    Level::Info,
                    format!(
                        "Group expired after {window}s without data: monitor={} firing={}",
                        monitor.id, firing.id
                    ),
                );
                results.push(expired);
            }
        }
        Ok(results)
    }

    // ---- health -----------------------------------------------------------------------------------

    /// `_note_failed_check`: best effort; returns the episode's offers.
    async fn note_failed_check(
        &mut self,
        monitor: &Monitor,
        error: &str,
        now: Timestamp,
        silences_at: Timestamp,
        check_id: &str,
    ) -> Transitions {
        if !counts_as_failed_check(Some(error)) {
            return Vec::new();
        }
        let counted = self
            .count_failed_check(monitor, error, now, silences_at, check_id)
            .await;
        let (opened, episodes, is_silenced) = match counted {
            Ok(Some(found)) => found,
            Ok(None) => return Vec::new(),
            Err(_) => {
                self.log(
                    Level::Error,
                    format!(
                        "monitor.failed_check_not_counted{} monitor_id={}",
                        self.signals.words().field(&self.owner_key),
                        monitor.id
                    ),
                );
                return Vec::new();
            }
        };
        let action = if is_silenced {
            TransitionAction::None
        } else {
            TransitionAction::DispatchFiring
        };
        let offers: Transitions = episodes
            .iter()
            .map(|e| {
                TransitionResult::new(&monitor.current_state, action, Some(e.clone()), is_silenced)
            })
            .collect();
        for episode in &episodes {
            let episode_error = unhealthy_error(episode);
            self.log(
                Level::Warning,
                format!(
                    "monitor.cant_check{} monitor_id={} firing_id={} since={} cadence_seconds={} cause={} \
                     silenced={} error={}",
                    self.signals.words().field(&self.owner_key),
                    monitor.id,
                    episode.id,
                    episode.started_at.isoformat(),
                    monitor.cadence_seconds,
                    cant_check_cause(Some(&episode_error)),
                    py_bool(is_silenced),
                    truncate(&episode_error, 200),
                ),
            );
        }
        if let Some(episode) = opened {
            self.log(
                Level::Warning,
                format!(
                    "monitor.unhealthy{} monitor_id={} firing_id={} failed_checks={} silenced={} error={}",
                    self.signals.words().field(&self.owner_key),
                    monitor.id,
                    episode.id,
                    UNHEALTHY_AFTER_FAILED_CHECKS,
                    py_bool(is_silenced),
                    truncate(error, 200),
                ),
            );
            self.emit_firings_metric(
                monitor,
                &[TransitionResult::new(
                    &monitor.current_state,
                    TransitionAction::None,
                    Some(episode),
                    false,
                )],
            );
        }
        offers
    }

    #[allow(clippy::type_complexity)]
    async fn count_failed_check(
        &mut self,
        monitor: &Monitor,
        error: &str,
        now: Timestamp,
        silences_at: Timestamp,
        check_id: &str,
    ) -> Result<Option<(Option<Firing>, Vec<Firing>, bool)>, Fail> {
        let silenced_first = self.is_silenced(monitor, silences_at).await?;
        let episode = unhealthy_episode(
            monitor,
            error,
            now,
            self.host.new_uuid(),
            self.host.wall_now(),
        );
        let owed = Owed::Page {
            delivery_id: (!silenced_first).then(|| self.host.new_uuid()),
        };
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self
            .store
            .record_failed_check(
                &fence,
                error,
                UNHEALTHY_AFTER_FAILED_CHECKS,
                &episode,
                check_id,
                COUNTED_CHECK_IDS_KEPT,
                &owed,
            )
            .await;
        let committed = self.fenced(result)?;
        self.writes.fenced_writes += 1;
        let opened = committed.value.clone();
        if let Some(stored) = &opened {
            self.writes.settle(
                &stored.id,
                &owed,
                committed.row_owed,
                &committed.delivery_ids,
            );
        }
        let episodes = match &opened {
            Some(stored) => vec![stored.clone()],
            None if monitor.unhealthy_since.is_some() => {
                Self::read(self.store.open_unhealthy_episodes(&monitor.id).await)?
            }
            None => Vec::new(),
        };
        if episodes.is_empty() {
            return Ok(None);
        }
        Ok(Some((opened, episodes, silenced_first)))
    }

    /// `_heal`: a successful check ends an unhealthy episode and resets the count (best effort).
    async fn heal(&mut self, monitor: &Monitor, now: Timestamp) -> Transitions {
        if monitor.failed_checks_in_a_row == 0 && monitor.unhealthy_since.is_none() {
            return Vec::new();
        }
        let mut healed = Vec::new();
        if self.heal_inner(monitor, now, &mut healed).await.is_err() {
            self.log(
                Level::Error,
                format!(
                    "monitor.health_not_reset{} monitor_id={}",
                    self.signals.words().field(&self.owner_key),
                    monitor.id
                ),
            );
        }
        self.emit_firings_metric(monitor, &healed);
        healed
    }

    async fn heal_inner(
        &mut self,
        monitor: &Monitor,
        now: Timestamp,
        healed: &mut Transitions,
    ) -> Result<(), Fail> {
        for firing in Self::read(self.store.open_unhealthy_episodes(&monitor.id).await)? {
            let owed = self.resolution_owed(&firing);
            let patch = object(vec![(
                "resolved_reason",
                Json::Str(UNHEALTHY_RESOLVED_REASON.into()),
            )]);
            let closed = self
                .close_firing_only(&firing.id, STATE_RESOLVED, now, Some(patch), owed)
                .await?;
            if closed.is_some() {
                self.log(
                    Level::Info,
                    format!(
                        "monitor.cant_check_closed{} monitor_id={} firing_id={} reason={}",
                        self.signals.words().field(&self.owner_key),
                        monitor.id,
                        firing.id,
                        UNHEALTHY_RESOLVED_REASON
                    ),
                );
            }
            let current = monitor.current_state.clone();
            if let Some(resolution) = self.emit_resolution(monitor, closed, &current).await? {
                self.log(
                    Level::Info,
                    format!(
                        "monitor.healthy_again{} monitor_id={} firing_id={} announced={}",
                        self.signals.words().field(&self.owner_key),
                        monitor.id,
                        firing.id,
                        py_bool(!resolution.is_silenced)
                    ),
                );
                healed.push(resolution);
            }
        }
        self.fail_fast()?;
        let fence = self.writes.fence.clone();
        let result = self.store.clear_failed_checks(&fence).await;
        self.fenced(result)?;
        self.writes.fenced_writes += 1;
        Ok(())
    }

    /// `reconcile_lost_all_clears`: re-drive closed, announced firings that lack an all-clear.
    async fn reconcile_lost_all_clears(
        &mut self,
        monitor: &Monitor,
        now: Timestamp,
    ) -> Result<Transitions, Fail> {
        let after = crate::monitor_evaluator_repository::add_micros(
            now,
            -i128::from(RECONCILE_LOOKBACK_SECONDS) * 1_000_000,
        );
        let before = crate::monitor_evaluator_repository::add_micros(
            now,
            -i128::from(RECONCILE_GRACE_SECONDS) * 1_000_000,
        );
        let lost = Self::read(
            self.store
                .closed_announced_unresolved(&monitor.id, after, before, RECONCILE_MAX_PER_TICK)
                .await,
        )?;
        if !lost.is_empty() {
            let ids: Vec<String> = lost
                .iter()
                .map(|f| struct_ql::pyfmt::str_repr(&f.id))
                .collect();
            self.log(
                Level::Info,
                format!(
                    "reconcile: re-driving {} lost all-clear(s) for monitor={}: [{}]",
                    lost.len(),
                    monitor.id,
                    ids.join(", ")
                ),
            );
        }
        Ok(lost
            .into_iter()
            .map(|f| {
                TransitionResult::new(
                    &monitor.current_state,
                    TransitionAction::DispatchResolved,
                    Some(f),
                    false,
                )
            })
            .collect())
    }
}

/// Python's `str(bool)`.
pub fn py_bool(value: bool) -> &'static str {
    if value {
        "True"
    } else {
        "False"
    }
}

/// `%.200s`: the first 200 characters.
pub fn truncate(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// The error of an each-new-row check whose rows hold a value a batch can't store (Rust
/// only).
pub fn unstorable_new_row_error() -> String {
    format!(
        "{UNSUPPORTED}a new row has a value Struct can't store with its alert yet (binary data, a decimal \
         number, a date and time, or a number that isn't finite)"
    )
}

/// `_evaluate_condition`'s mapping (ungrouped).
fn map_plain(
    result: &ConditionResult,
    duration_ms: i64,
    read_cursor: Option<RowCursor>,
) -> Outcome {
    let failed = |text: &str| Outcome::failed(false, CheckError::own(text), duration_ms);
    if result.groups.iter().any(|g| !g.key.is_empty()) {
        return failed(
            "The condition returned grouped results, but the monitor has no group keys.",
        );
    }
    let Some(group) = result.groups.first().filter(|g| !g.missing) else {
        return Outcome::Plain(PlainResult {
            value: None,
            breached: false,
            no_data: true,
            error: None,
            retry: false,
            evidence: None,
            observation: Some(observe_condition(result, false, true)),
            duration_ms,
            new_rows: None,
        });
    };
    let value = match finite_value(group.value) {
        Ok(v) => v,
        Err(text) => return failed(&text),
    };
    let observation = Some(observe_condition(result, false, false));
    if let Some(new_rows) = &result.new_rows {
        // The firing a breach on rows opens keeps what `_new_rows_details` makes of them. A row with a
        // value its `json.dumps` can't store (bytes, a `Decimal`, a `datetime`, a non-finite float) fails
        // the check here, before its write phase writes anything, even while open batches would hold the
        // rows back.
        let details = if group.breach && !new_rows.rows.is_empty() {
            match crate::monitor_batch_summary::new_rows_details(&new_rows.rows) {
                Some(details) => Some(details),
                None => return failed(&unstorable_new_row_error()),
            }
        } else {
            None
        };
        return Outcome::Plain(PlainResult {
            value,
            breached: group.breach,
            no_data: false,
            error: None,
            retry: false,
            evidence: None,
            observation,
            duration_ms,
            new_rows: Some(Box::new(NewRowBatch {
                rows: new_rows.rows.clone(),
                cursor: new_rows.cursor.clone(),
                read_cursor,
                details,
            })),
        });
    }
    Outcome::Plain(PlainResult {
        value,
        breached: group.breach,
        no_data: false,
        error: None,
        retry: false,
        evidence: group.evidence.clone(),
        observation,
        duration_ms,
        new_rows: None,
    })
}

/// Test the decoded condition at silence. The caller already handled decoding errors.
fn fires_at_silence(monitor: &Monitor, ungrouped: &[(String, Option<f64>)]) -> bool {
    let Source::Condition(doc) = condition_source(monitor) else {
        return false;
    };
    decide::detect_fires_at_silence(&doc.detect, ungrouped)
}

/// `opt_str` re-exported for the runner's logs.
pub fn json_str(value: Option<&str>) -> Json {
    opt_str(value)
}
